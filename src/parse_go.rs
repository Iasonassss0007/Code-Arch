//! Go AST extraction: package name, imports, selector refs, symbols, and HTTP routes
//! (net/http incl. Go 1.22 method patterns, Gin, Echo, Chi, Fiber).

use crate::parse::{
    FileParse, OpenPrefix, Route, RouterMount, is_open_route, normalize_http_method, normalize_url, prefix_shape, routes_for,
};
use crate::types::{RawRef, Symbol, SymbolKind};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

const MAX_DEPTH: usize = 400;

const GO_ROUTE_METHODS: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "Any",
    "Get", "Post", "Put", "Patch", "Delete", "Head", "Options",
];

pub fn extract(root: Node, src: &str, out: &mut FileParse) {
    let mut alias_set: HashSet<String> = HashSet::new();
    let mut group_prefixes: HashMap<String, Vec<String>> = HashMap::new();
    collect_imports_and_groups(root, src, &mut alias_set, &mut group_prefixes, out);
    let mut scope_prefix: Vec<String> = Vec::new();
    visit(root, src, &alias_set, &group_prefixes, &mut scope_prefix, 0, out);

    out.urls.sort();
    out.urls.dedup();
    out.go_imports.sort();
    out.go_imports.dedup();
    out.go_selectors.sort();
    out.go_selectors.dedup();
}

fn node_text<'a>(node: Node, src: &'a str) -> Option<&'a str> {
    src.get(node.start_byte()..node.end_byte())
}

fn go_string_value(node: Node, src: &str) -> Option<String> {
    let raw = node_text(node, src)?;
    match node.kind() {
        "interpreted_string_literal" if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') => {
            Some(raw[1..raw.len() - 1].to_string())
        }
        "raw_string_literal" if raw.len() >= 2 && raw.starts_with('`') && raw.ends_with('`') => {
            Some(raw[1..raw.len() - 1].to_string())
        }
        _ => None,
    }
}

fn is_exported_go_ident(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

fn default_go_pkg_alias(import_path: &str) -> String {
    let mut parts = import_path.rsplit('/');
    let last = parts.next().unwrap_or(import_path);
    // Strip `/v2`, `/v3`, ... major version suffix to find the package identifier.
    let seg = if let Some(num) = last.strip_prefix('v')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        parts.next().unwrap_or(last)
    } else {
        last
    };
    seg.rsplit('-').next().unwrap_or(seg).to_string()
}

fn collect_imports_and_groups(
    root: Node,
    src: &str,
    alias_set: &mut HashSet<String>,
    group_prefixes: &mut HashMap<String, Vec<String>>,
    out: &mut FileParse,
) {
    // Walk top-down (pre-order) so chained groups `v1 := r.Group("/api"); items := v1.Group("/items")`
    // resolve in declaration order.
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "package_clause" => {
                let mut cur = node.walk();
                if let Some(pkg) = node
                    .named_children(&mut cur)
                    .find(|c| c.kind() == "package_identifier")
                    .and_then(|n| node_text(n, src))
                {
                    out.go_package = Some(pkg.to_string());
                }
            }
            "import_spec" => {
                if let Some(path_node) = node.child_by_field_name("path")
                    && let Some(spec) = go_string_value(path_node, src)
                {
                    let line = node.start_position().row + 1;
                    let alias = node
                        .child_by_field_name("name")
                        .and_then(|n| node_text(n, src))
                        .map(str::to_string)
                        .unwrap_or_else(|| default_go_pkg_alias(&spec));
                    if alias != "_" && alias != "." && !alias.is_empty() {
                        alias_set.insert(alias.clone());
                    }
                    out.go_imports.push((alias, spec.clone()));
                    out.refs.push(RawRef { specifier: spec, line });
                }
                continue;
            }
            "short_var_declaration" | "assignment_statement" => {
                record_group_assignment(node, src, group_prefixes);
            }
            _ => {}
        }
        let mut cur = node.walk();
        let kids: Vec<_> = node.named_children(&mut cur).collect();
        stack.extend(kids.into_iter().rev());
    }
}

fn call_args(call: Node) -> Vec<Node> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cur = args.walk();
    args.named_children(&mut cur).collect()
}

fn record_group_assignment(node: Node, src: &str, group_prefixes: &mut HashMap<String, Vec<String>>) {
    let (Some(left), Some(right)) = (node.child_by_field_name("left"), node.child_by_field_name("right")) else {
        return;
    };
    let mut lcur = left.walk();
    let mut rcur = right.walk();
    let lhs_var = left
        .named_children(&mut lcur)
        .next()
        .filter(|n| n.kind() == "identifier")
        .and_then(|n| node_text(n, src));
    let rhs_call = right.named_children(&mut rcur).next().filter(|n| n.kind() == "call_expression");
    let (Some(var), Some(call)) = (lhs_var, rhs_call) else {
        return;
    };
    let Some(func) = call.child_by_field_name("function").filter(|f| f.kind() == "selector_expression") else {
        return;
    };
    let Some(method) = func.child_by_field_name("field").and_then(|f| node_text(f, src)) else {
        return;
    };
    if !matches!(method, "Group" | "PathPrefix") {
        return;
    }
    let args = call_args(call);
    let Some(raw) = args.first().and_then(|a| go_string_value(*a, src)) else {
        return;
    };
    let mut segs = func
        .child_by_field_name("operand")
        .and_then(|o| node_text(o, src))
        .and_then(|recv| group_prefixes.get(recv))
        .cloned()
        .unwrap_or_default();
    segs.extend(prefix_shape(&raw));
    if !segs.is_empty() {
        group_prefixes.insert(var.to_string(), segs);
    }
}

fn visit(
    node: Node,
    src: &str,
    alias_set: &HashSet<String>,
    group_prefixes: &HashMap<String, Vec<String>>,
    scope_prefix: &mut Vec<String>,
    depth: usize,
    out: &mut FileParse,
) {
    if depth > MAX_DEPTH {
        out.partial = true;
        return;
    }
    let line = node.start_position().row + 1;
    match node.kind() {
        "function_declaration" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Function,
                    exported: is_exported_go_ident(name),
                    line,
                });
            }
        }
        "method_declaration" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Method,
                    exported: is_exported_go_ident(name),
                    line,
                });
            }
        }
        "type_spec" => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && name.len() >= 2
            {
                let kind = if node.child_by_field_name("type").is_some_and(|t| t.kind() == "interface_type") {
                    SymbolKind::Interface
                } else {
                    SymbolKind::Class
                };
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind,
                    exported: is_exported_go_ident(name),
                    line,
                });
            }
        }
        "const_spec" | "var_spec" if depth <= 3 => {
            if let Some(name) = node.child_by_field_name("name").and_then(|n| node_text(n, src))
                && is_exported_go_ident(name)
                && name.len() >= 2
            {
                out.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Const,
                    exported: true,
                    line,
                });
            }
        }
        "selector_expression" => {
            if let (Some(op), Some(field)) = (
                node.child_by_field_name("operand").filter(|o| o.kind() == "identifier").and_then(|o| node_text(o, src)),
                node.child_by_field_name("field").and_then(|f| node_text(f, src)),
            ) && alias_set.contains(op)
                && is_exported_go_ident(field)
            {
                out.go_selectors.push((op.to_string(), field.to_string()));
            }
        }
        "call_expression" => {
            if let Some((prefix_segs, body_arg)) = chi_route_scope(node, src) {
                let prev_len = scope_prefix.len();
                scope_prefix.extend(prefix_segs);
                visit(body_arg, src, alias_set, group_prefixes, scope_prefix, depth + 1, out);
                scope_prefix.truncate(prev_len);
                return;
            }
            if let Some(mount) = go_router_mount(node, src, scope_prefix, group_prefixes) {
                out.router_mounts.push(mount);
            }
            out.open_prefixes.extend(go_handled_prefix(node, src, scope_prefix, group_prefixes));
            if let Some(routes) = go_routes_from_call(node, src, scope_prefix, group_prefixes) {
                if let Some(u) = normalize_url(&format!("/{}", routes[0].segments.join("/"))) {
                    out.urls.push(u);
                }
                out.routes.extend(routes);
            }
        }
        _ => {}
    }

    let mut cur = node.walk();
    for child in node.named_children(&mut cur) {
        visit(child, src, alias_set, group_prefixes, scope_prefix, depth + 1, out);
    }
}

fn chi_route_scope<'a>(call: Node<'a>, src: &str) -> Option<(Vec<String>, Node<'a>)> {
    let func = call.child_by_field_name("function").filter(|f| f.kind() == "selector_expression")?;
    let method = func.child_by_field_name("field").and_then(|f| node_text(f, src))?;
    if method != "Route" {
        return None;
    }
    let args = call_args(call);
    if args.len() < 2 {
        return None;
    }
    let raw = go_string_value(args[0], src)?;
    let last = *args.last()?;
    if last.kind() != "func_literal" {
        return None;
    }
    Some((prefix_shape(&raw), last))
}

fn go_router_mount(
    call: Node,
    src: &str,
    scope_prefix: &[String],
    group_prefixes: &HashMap<String, Vec<String>>,
) -> Option<RouterMount> {
    let func = call.child_by_field_name("function").filter(|f| f.kind() == "selector_expression")?;
    let method = func.child_by_field_name("field").and_then(|f| node_text(f, src))?;
    if method != "Mount" {
        return None;
    }
    let args = call_args(call);
    if args.len() < 2 {
        return None;
    }
    let raw = go_string_value(args[0], src)?;
    let recv = func.child_by_field_name("operand").and_then(|o| node_text(o, src)).unwrap_or("");
    let mut prefix = full_prefix(recv, scope_prefix, group_prefixes);
    prefix.extend(prefix_shape(&raw));
    if prefix.is_empty() {
        return None;
    }
    let target = go_mount_target(args[1], src)?;
    Some(RouterMount { prefix, target, external: false, prefix_const: None })
}

fn full_prefix(recv: &str, scope_prefix: &[String], group_prefixes: &HashMap<String, Vec<String>>) -> Vec<String> {
    scope_prefix.iter().chain(group_prefixes.get(recv).into_iter().flatten()).cloned().collect()
}

fn go_handled_prefix(call: Node, src: &str, scope_prefix: &[String], group_prefixes: &HashMap<String, Vec<String>>) -> Option<OpenPrefix> {
    let mut current = call;
    let mut is_handled = false;
    loop {
        let func = current.child_by_field_name("function").filter(|f| f.kind() == "selector_expression")?;
        let method = func.child_by_field_name("field").and_then(|f| node_text(f, src))?;
        let operand = func.child_by_field_name("operand")?;
        if method == "PathPrefix" && is_handled {
            let mut prefix = full_prefix(node_text(operand, src)?, scope_prefix, group_prefixes);
            prefix.extend(prefix_shape(&go_string_value(*call_args(current).first()?, src)?));
            return (!prefix.is_empty()).then_some(OpenPrefix { prefix, external: true });
        }
        is_handled |= matches!(method, "Handler" | "HandlerFunc");
        if !is_handled || operand.kind() != "call_expression" {
            return None;
        }
        current = operand;
    }
}

fn go_mount_target(arg: Node, src: &str) -> Option<String> {
    match arg.kind() {
        "identifier" => node_text(arg, src).map(str::to_string),
        "selector_expression" => arg.child_by_field_name("operand").and_then(|o| node_text(o, src)).map(str::to_string),
        "call_expression" => {
            let f = arg.child_by_field_name("function")?;
            match f.kind() {
                "identifier" => node_text(f, src).map(str::to_string),
                "selector_expression" => f
                    .child_by_field_name("operand")
                    .and_then(|o| node_text(o, src))
                    .map(str::to_string),
                _ => None,
            }
        }
        _ => None,
    }
}

fn split_go_122_pattern(raw: &str) -> (Option<String>, &str) {
    let trimmed = raw.trim();
    if let Some((verb, rest)) = trimmed.split_once(' ')
        && let Some(m) = normalize_http_method(verb)
    {
        return (Some(m), rest.trim());
    }
    (None, trimmed)
}

fn go_handler_name(arg: Node, src: &str) -> Option<String> {
    match arg.kind() {
        "identifier" => node_text(arg, src).map(str::to_string),
        "selector_expression" => arg.child_by_field_name("field").and_then(|f| node_text(f, src)).map(str::to_string),
        "call_expression" => {
            // e.g. `http.HandlerFunc(readItems)` -> extract inner handler if single arg.
            let args = call_args(arg);
            if args.len() == 1 {
                go_handler_name(args[0], src)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn go_routes_from_call(
    call: Node,
    src: &str,
    scope_prefix: &[String],
    group_prefixes: &HashMap<String, Vec<String>>,
) -> Option<Vec<Route>> {
    let func = call.child_by_field_name("function").filter(|f| f.kind() == "selector_expression")?;
    let method_name = func.child_by_field_name("field").and_then(|f| node_text(f, src))?;
    let recv_text = func.child_by_field_name("operand").and_then(|o| node_text(o, src)).unwrap_or("");
    let args = call_args(call);
    if args.len() < 2 {
        return None;
    }
    let raw_arg = go_string_value(args[0], src)?;

    let (http_method, pattern): (Option<String>, &str) = if matches!(method_name, "HandleFunc" | "Handle") {
        let (m, pat) = split_go_122_pattern(&raw_arg);
        if !pat.starts_with('/') {
            return None;
        }
        (m, pat)
    } else if GO_ROUTE_METHODS.contains(&method_name) {
        // Guard against `http.Get(url)` / `http.Post(url, contentType, body)` client calls.
        if recv_text == "http" {
            return None;
        }
        let has_prefix = !scope_prefix.is_empty() || group_prefixes.contains_key(recv_text);
        if !raw_arg.starts_with('/') && !(raw_arg.is_empty() && has_prefix) {
            return None;
        }
        (normalize_http_method(method_name), raw_arg.as_str())
    } else {
        return None;
    };

    let prefix = full_prefix(recv_text, scope_prefix, group_prefixes);
    let last = *args.last()?;
    let open = is_open_route(pattern) || (matches!(method_name, "HandleFunc" | "Handle") && pattern.len() > 1 && pattern.ends_with('/'));
    let mut routes = routes_for(&prefix, pattern, "", http_method.clone(), open);
    let segments = &routes[0].segments;
    if segments.is_empty() && !pattern.starts_with('/') {
        return None;
    }
    let view = go_handler_name(last, src).unwrap_or_else(|| {
        let verb = http_method.as_deref().unwrap_or("ANY");
        format!("{verb} /{}", segments.join("/"))
    });
    routes.iter_mut().for_each(|r| r.view.clone_from(&view));
    Some(routes)
}
