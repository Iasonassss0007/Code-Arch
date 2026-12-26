//! Rust AST extraction: `mod` declarations, `use`/`pub use` trees, `crate::`/`super::`
//! scoped paths, symbols, and HTTP routes (Axum, Actix-web, Rocket).

use crate::parse::{
    FileParse, ImportBinding, OpenPrefix, Route, RouterMount, literal_segments, normalize_http_method,
    normalize_url, route_segments, route_shape,
};
use crate::types::{RawRef, Symbol, SymbolKind};
use tree_sitter::Node;

const MAX_DEPTH: usize = 400;

pub fn extract(root: Node, src: &str, out: &mut FileParse) {
    let mut scope_prefix: Vec<String> = Vec::new();
    visit(root, src, false, 0, &mut scope_prefix, 0, out);
    out.urls.sort();
    out.urls.dedup();
    out.bindings.sort();
    out.bindings.dedup();
}

fn node_text<'a>(node: Node, src: &'a str) -> Option<&'a str> {
    src.get(node.start_byte()..node.end_byte())
}

fn rust_string_value(node: Node, src: &str) -> Option<String> {
    let raw = node_text(node, src)?;
    match node.kind() {
        "string_literal" => {
            let trimmed = raw.strip_prefix('b').unwrap_or(raw);
            (trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"'))
                .then(|| trimmed[1..trimmed.len() - 1].to_string())
        }
        "raw_string_literal" => {
            let trimmed = raw.strip_prefix('b').unwrap_or(raw).strip_prefix('r')?;
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            let inner = trimmed.get(hashes..trimmed.len().checked_sub(hashes)?)?;
            (inner.len() >= 2 && inner.starts_with('"') && inner.ends_with('"'))
                .then(|| inner[1..inner.len() - 1].to_string())
        }
        _ => None,
    }
}

fn has_pub_visibility(node: Node, src: &str) -> bool {
    let mut cur = node.walk();
    node.children(&mut cur)
        .any(|c| c.kind() == "visibility_modifier" && node_text(c, src).is_some_and(|t| t.starts_with("pub")))
}

fn is_rust_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn visit(
    node: Node,
    src: &str,
    in_use: bool,
    inline_mod_depth: usize,
    scope_prefix: &mut Vec<String>,
    depth: usize,
    out: &mut FileParse,
) {
    if depth > MAX_DEPTH {
        out.partial = true;
        return;
    }
    let kind = node.kind();
    let line = node.start_position().row + 1;

    match kind {
        "mod_item" => {
            // External file module `mod foo;` has no `body` (`declaration_list`).
            if node.child_by_field_name("body").is_none()
                && let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && is_rust_ident(name)
            {
                let spec = format!("mod:{name}");
                let exported = has_pub_visibility(node, src).then(|| name.to_string());
                out.refs.push(RawRef { specifier: spec.clone(), line });
                out.bindings.push(ImportBinding { specifier: spec, imported: "*".into(), exported });
                return;
            }
            // Inline `mod tests { ... }` increases inline module nesting so `use super::*;`
            // inside `mod tests` stays within this file instead of resolving to `src/lib.rs`.
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                visit(child, src, in_use, inline_mod_depth + 1, scope_prefix, depth + 1, out);
            }
            return;
        }
        "use_declaration" => {
            let is_pub = has_pub_visibility(node, src);
            if let Some(arg) = node.child_by_field_name("argument") {
                let mut prefix = Vec::new();
                collect_use_tree(arg, src, line, is_pub, inline_mod_depth, &mut prefix, out);
            }
            return;
        }
        "function_item" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                let exported = has_pub_visibility(node, src);
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Function,
                    exported,
                    line,
                });
                extract_attr_routes_for_fn(node, name, src, out);
            }
        }
        "struct_item" | "enum_item" | "union_item" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Class,
                    exported: has_pub_visibility(node, src),
                    line,
                });
            }
        }
        "trait_item" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Interface,
                    exported: has_pub_visibility(node, src),
                    line,
                });
            }
        }
        "type_item" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::TypeAlias,
                    exported: has_pub_visibility(node, src),
                    line,
                });
            }
        }
        "const_item" | "static_item" if depth <= 3 => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Const,
                    exported: has_pub_visibility(node, src),
                    line,
                });
            }
        }
        "scoped_identifier" if !in_use => {
            // Only process outermost scoped_identifier (avoid duplicate prefixes of `crate::a::b::c`).
            if !node.parent().is_some_and(|p| p.kind() == "scoped_identifier")
                && let Some(raw) = node_text(node, src)
            {
                let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
                if (clean.starts_with("crate::") || clean.starts_with("super::"))
                    && !clean.contains('<')
                {
                    let segs: Vec<String> = clean.split("::").map(str::to_string).collect();
                    if segs.len() >= 2 && segs.iter().all(|s| is_rust_ident(s)) {
                        emit_use_path(&segs, None, false, line, false, inline_mod_depth, out);
                    }
                }
            }
        }
        "call_expression" => {
            if let Some(nest) = axum_or_actix_nest(node, src) {
                if let Some(m) = nest.mount {
                    out.router_mounts.push(m);
                }
                // Visit the outer receiver chain WITHOUT the nested prefix, then visit the nested
                // router expression WITH the nested prefix pushed.
                if let Some(recv) = nest.receiver {
                    visit(recv, src, in_use, inline_mod_depth, scope_prefix, depth + 1, out);
                }
                let prev_len = scope_prefix.len();
                if !nest.prefix_shape.is_empty() {
                    out.open_prefixes.push(OpenPrefix { prefix: scope_prefix.iter().chain(&nest.prefix_shape).cloned().collect(), external: false });
                }
                scope_prefix.extend(nest.prefix_shape);
                visit(nest.inner_arg, src, in_use, inline_mod_depth, scope_prefix, depth + 1, out);
                scope_prefix.truncate(prev_len);
                return;
            }
            extract_axum_or_actix_route_call(node, src, scope_prefix, out);
        }
        _ => {}
    }

    let mut cur = node.walk();
    for child in node.named_children(&mut cur) {
        visit(child, src, in_use || kind == "use_declaration", inline_mod_depth, scope_prefix, depth + 1, out);
    }
}

fn collect_use_tree(
    node: Node,
    src: &str,
    line: usize,
    is_pub: bool,
    inline_mod_depth: usize,
    prefix: &mut Vec<String>,
    out: &mut FileParse,
) {
    match node.kind() {
        "identifier" | "crate" | "super" | "self" => {
            let Some(seg) = node_text(node, src) else { return };
            let mut full = prefix.clone();
            if seg != "self" || full.is_empty() {
                full.push(seg.to_string());
            }
            emit_use_path(&full, None, seg == "self" && !prefix.is_empty(), line, is_pub, inline_mod_depth, out);
        }
        "scoped_identifier" => {
            let mut segs = prefix.clone();
            collect_scoped_segments(node, src, &mut segs);
            emit_use_path(&segs, None, false, line, is_pub, inline_mod_depth, out);
        }
        "use_as_clause" => {
            let alias = node.child_by_field_name("alias").and_then(|n| node_text(n, src)).map(str::to_string);
            let Some(path) = node.child_by_field_name("path") else { return };
            let mut segs = prefix.clone();
            let is_self_alias = path.kind() == "self";
            if !is_self_alias {
                collect_scoped_segments(path, src, &mut segs);
            }
            emit_use_path(&segs, alias, is_self_alias, line, is_pub, inline_mod_depth, out);
        }
        "use_wildcard" => {
            let mut segs = prefix.clone();
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                collect_scoped_segments(child, src, &mut segs);
            }
            emit_use_path(&segs, None, true, line, is_pub, inline_mod_depth, out);
        }
        "scoped_use_list" => {
            let prev = prefix.len();
            if let Some(path) = node.child_by_field_name("path") {
                collect_scoped_segments(path, src, prefix);
            }
            if let Some(list) = node.child_by_field_name("list") {
                collect_use_tree(list, src, line, is_pub, inline_mod_depth, prefix, out);
            }
            prefix.truncate(prev);
        }
        "use_list" => {
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                collect_use_tree(child, src, line, is_pub, inline_mod_depth, prefix, out);
            }
        }
        _ => {}
    }
}

fn collect_scoped_segments(node: Node, src: &str, out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                collect_scoped_segments(p, src, out);
            }
            if let Some(n) = node.child_by_field_name("name").and_then(|x| node_text(x, src)) {
                out.push(n.to_string());
            }
        }
        "identifier" | "crate" | "super" | "self" => {
            if let Some(t) = node_text(node, src) {
                out.push(t.to_string());
            }
        }
        _ => {}
    }
}

fn emit_use_path(
    segs: &[String],
    alias: Option<String>,
    is_wildcard: bool,
    line: usize,
    is_pub: bool,
    inline_mod_depth: usize,
    out: &mut FileParse,
) {
    if segs.is_empty() {
        return;
    }
    let effective: &[String] = if segs[0] == "super" && inline_mod_depth > 0 {
        let n_supers = segs.iter().take_while(|s| s.as_str() == "super").count();
        if n_supers <= inline_mod_depth {
            // `use super::...` inside an inline `mod tests { ... }` stays within this file.
            return;
        }
        &segs[inline_mod_depth..]
    } else if segs[0] == "self" && inline_mod_depth > 0 {
        return;
    } else {
        segs
    };
    if effective.is_empty() {
        return;
    }
    let spec = effective.join("::");
    let imported = if is_wildcard {
        "*".to_string()
    } else {
        effective.last().cloned().unwrap_or_else(|| "*".into())
    };
    let exported = if is_pub {
        if is_wildcard {
            Some("*".to_string())
        } else {
            Some(alias.unwrap_or_else(|| imported.clone()))
        }
    } else {
        None
    };
    out.refs.push(RawRef { specifier: spec.clone(), line });
    out.bindings.push(ImportBinding { specifier: spec, imported, exported });
}

fn extract_attr_routes_for_fn(func: Node, fn_name: &str, src: &str, out: &mut FileParse) {
    // Walk immediately preceding sibling `attribute_item` nodes (`#[get("/api/...")]`,
    // `#[actix_web::post("/api/...")]`, `#[rocket::delete("/api/...")]`, `#[route("/api/...", method = "GET")]`).
    let mut prev = func.prev_named_sibling();
    while let Some(attr) = prev {
        if attr.kind() != "attribute_item" {
            break;
        }
        if let Some((method, raw_path)) = parse_route_attribute(attr, src) {
            let segments = route_segments(&raw_path);
            let shape = route_shape(&raw_path);
            if !segments.is_empty() || raw_path.starts_with('/') {
                if let Some(u) = normalize_url(&raw_path) {
                    out.urls.push(u);
                }
                out.routes.push(Route {
                    segments,
                    view: fn_name.to_string(),
                    method,
                    shape,
                    open: crate::parse::is_open_route(&raw_path) || raw_path.contains("..>"),
                });
            }
        }
        prev = attr.prev_named_sibling();
    }
}

fn parse_route_attribute(attr_item: Node, src: &str) -> Option<(Option<String>, String)> {
    let text = node_text(attr_item, src)?.trim();
    let inner = text.strip_prefix("#[")?.strip_suffix(']')?.trim();
    let (head, args_raw) = inner.split_once('(')?;
    let args = args_raw.strip_suffix(')')?;
    let macro_leaf = head.trim().rsplit("::").next()?.trim();
    let mut method = normalize_http_method(macro_leaf);
    if method.is_none() && macro_leaf != "route" {
        return None;
    }
    let path = extract_first_quoted_string(args)?;
    if !path.starts_with('/') {
        return None;
    }
    if method.is_none()
        && let Some(idx) = args.find("method")
        && let Some(m) = extract_first_quoted_string(&args[idx..])
    {
        method = normalize_http_method(&m);
    }
    Some((method, path))
}

fn extract_first_quoted_string(s: &str) -> Option<String> {
    let start = s.find('"')?;
    let rest = &s[start + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn rust_call_args(call: Node) -> Vec<Node> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cur = args.walk();
    args.named_children(&mut cur).collect()
}

struct NestInfo<'a> {
    prefix_shape: Vec<String>,
    receiver: Option<Node<'a>>,
    inner_arg: Node<'a>,
    mount: Option<RouterMount>,
}

fn axum_or_actix_nest<'a>(call: Node<'a>, src: &str) -> Option<NestInfo<'a>> {
    let func = call.child_by_field_name("function")?;
    let (receiver, method) = match func.kind() {
        "field_expression" => (
            func.child_by_field_name("value"),
            func.child_by_field_name("field").and_then(|f| node_text(f, src))?,
        ),
        "scoped_identifier" => (
            None,
            func.child_by_field_name("name").and_then(|n| node_text(n, src))?,
        ),
        _ => return None,
    };
    if !matches!(method, "nest" | "nest_service" | "scope") {
        return None;
    }
    let args = rust_call_args(call);
    let raw = rust_string_value(*args.first()?, src)?;
    if !raw.starts_with('/') {
        return None;
    }
    let prefix_shape = crate::parse::prefix_shape(&raw);
    if prefix_shape.is_empty() {
        return None;
    }
    if method == "scope" {
        return None;
    }
    let inner_arg = *args.get(1)?;
    let mount = rust_mount_target(inner_arg, src).map(|target| RouterMount {
        prefix: prefix_shape.clone(),
        target,
        external: false,
        prefix_const: None,
    });
    Some(NestInfo { prefix_shape, receiver, inner_arg, mount })
}

fn rust_mount_target(arg: Node, src: &str) -> Option<String> {
    match arg.kind() {
        "identifier" => node_text(arg, src).map(str::to_string),
        "call_expression" => {
            let f = arg.child_by_field_name("function")?;
            match f.kind() {
                "identifier" => node_text(f, src).map(str::to_string),
                "scoped_identifier" => {
                    let text = node_text(f, src)?;
                    // `items::router()` -> target module/fn `"items"` (or `"items::router"`).
                    let parts: Vec<&str> = text.split("::").map(str::trim).collect();
                    if parts.len() >= 2 && parts[0] != "Router" {
                        Some(parts[parts.len() - 2].to_string())
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn extract_axum_or_actix_route_call(
    call: Node,
    src: &str,
    scope_prefix: &[String],
    out: &mut FileParse,
) {
    let Some(func) = call.child_by_field_name("function").filter(|f| f.kind() == "field_expression") else {
        return;
    };
    let Some(method) = func.child_by_field_name("field").and_then(|f| node_text(f, src)) else {
        return;
    };
    if method != "route" {
        return;
    }
    let args = rust_call_args(call);
    if args.len() < 2 {
        return;
    }
    let Some(raw_path) = rust_string_value(args[0], src) else {
        return;
    };
    if !raw_path.starts_with('/') {
        return;
    }
    let mut base_shape = scope_prefix.to_vec();
    // Also pick up enclosing Actix `web::scope("/api/v1").route(...)` receiver chain!
    if let Some(recv) = func.child_by_field_name("value") {
        let mut chain_prefix = Vec::new();
        collect_actix_scope_chain(recv, src, &mut chain_prefix);
        if !chain_prefix.is_empty() {
            chain_prefix.extend(base_shape);
            base_shape = chain_prefix;
        }
    }
    base_shape.extend(route_shape(&raw_path));
    let base_segs = literal_segments(&base_shape);
    if base_segs.is_empty() && !raw_path.starts_with('/') {
        return;
    }

    let mut handlers: Vec<(Option<String>, String)> = Vec::new();
    collect_axum_method_handlers(args[1], src, &mut handlers);
    if handlers.is_empty() {
        return;
    }
    if let Some(u) = normalize_url(&format!("/{}", base_segs.join("/"))) {
        out.urls.push(u);
    }
    for (http_method, view) in handlers {
        out.routes.push(Route {
            segments: base_segs.clone(),
            view,
            method: http_method,
            shape: base_shape.clone(),
            open: crate::parse::is_open_route(&raw_path),
        });
    }
}

fn collect_actix_scope_chain(node: Node, src: &str, out: &mut Vec<String>) {
    if node.kind() != "call_expression" {
        return;
    }
    let Some(func) = node.child_by_field_name("function") else { return };
    if func.kind() == "field_expression" {
        if let Some(recv) = func.child_by_field_name("value") {
            collect_actix_scope_chain(recv, src, out);
        }
        if func.child_by_field_name("field").and_then(|f| node_text(f, src)) == Some("scope")
            && let Some(raw) = rust_call_args(node).first().and_then(|a| rust_string_value(*a, src))
        {
            out.extend(crate::parse::prefix_shape(&raw));
        }
    } else if func.kind() == "scoped_identifier"
        && func.child_by_field_name("name").and_then(|n| node_text(n, src)) == Some("scope")
        && let Some(raw) = rust_call_args(node).first().and_then(|a| rust_string_value(*a, src))
    {
        out.extend(crate::parse::prefix_shape(&raw));
    }
}

fn collect_axum_method_handlers(node: Node, src: &str, out: &mut Vec<(Option<String>, String)>) {
    if node.kind() != "call_expression" {
        return;
    }
    let Some(func) = node.child_by_field_name("function") else { return };
    let args = rust_call_args(node);
    match func.kind() {
        // `get(read_items)` or `axum::routing::get(read_items)`
        "identifier" | "scoped_identifier" => {
            let leaf = match func.kind() {
                "identifier" => node_text(func, src),
                _ => func.child_by_field_name("name").and_then(|n| node_text(n, src)),
            };
            if let Some(verb) = leaf.and_then(normalize_http_method)
                && let Some(&handler_arg) = args.first()
                && let Some(name) = rust_handler_name(handler_arg, src)
            {
                out.push((Some(verb), name));
            }
        }
        // Chained `.post(create_item)` or Actix `web::get().to(read_items)`
        "field_expression" => {
            let recv = func.child_by_field_name("value");
            let field = func.child_by_field_name("field").and_then(|f| node_text(f, src));
            if field == Some("to")
                && let Some(r) = recv
                && let Some(verb) = actix_web_verb(r, src)
                && let Some(&handler_arg) = args.first()
                && let Some(name) = rust_handler_name(handler_arg, src)
            {
                out.push((Some(verb), name));
                return;
            }
            if let Some(r) = recv {
                collect_axum_method_handlers(r, src, out);
            }
            if let Some(verb) = field.and_then(normalize_http_method)
                && let Some(&handler_arg) = args.first()
                && let Some(name) = rust_handler_name(handler_arg, src)
            {
                out.push((Some(verb), name));
            }
        }
        _ => {}
    }
}

fn actix_web_verb(node: Node, src: &str) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    let leaf = match func.kind() {
        "identifier" => node_text(func, src)?,
        "scoped_identifier" => func.child_by_field_name("name").and_then(|n| node_text(n, src))?,
        _ => return None,
    };
    normalize_http_method(leaf)
}

fn rust_handler_name(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "identifier" => node_text(node, src).map(str::to_string),
        "scoped_identifier" => node.child_by_field_name("name").and_then(|n| node_text(n, src)).map(str::to_string),
        _ => None,
    }
}
