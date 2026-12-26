# codearch

`codearch` gives AI coding agents an accurate map of your codebase.

Agents usually explore code with text search, which misses indirect connections and fills their context with irrelevant files. `codearch` reads the code itself and records how files, packages and API routes connect, including calls from the frontend to the backend. An agent can then ask what depends on a file, or what a change will break, and get a short, exact answer.

It runs entirely on your machine as an MCP server. The index is built on the first question, stays up to date as files change, and is stored outside your repository. TypeScript, JavaScript, Python, Go and Rust projects are supported, along with their common web frameworks.

## Install

```sh
npx -y @iasonas/codearch setup
```

This configures the coding agents it finds on your machine, such as Claude Code and Cursor. You can also use `codearch` from the command line: run `npx -y @iasonas/codearch --help`.

## Results

In 26 tasks on four open-source repositories, agents scored 94% F1 with `codearch` and 52% with grep, and used 77% fewer tokens.

![Benchmark of codearch and grep: accuracy by task type and cost per task](docs/images/agent-quality.svg)

## License

[MIT](LICENSE)
