# Go (`den go`)

`den go` debugs Go packages, tests, binaries and running processes with Den's
debugger via Delve (`dlv dap`). It speaks Den's debug protocol v1
([debugger.md](debugger.md)) to Den and DAP to Delve.

## Requirements

Install Delve once:

```sh
go install github.com/go-delve/delve/cmd/dlv@latest
```

`den go` finds `dlv` via `--dlv`, `DEN_DLV`, `PATH`, `$GOPATH/bin`, `~/go/bin`,
`/opt/homebrew/bin` or `/usr/local/bin`.

## Launch file (`.den/debug.json`)

Default template for a Go project (package + inline Run/Debug on `func Test...`):

```json
{
    "command": "den go --port ${port} ${file}",
    "tests": {
        "match": "^func (Test\\w*)\\(",
        "run": "go test -v -run ^${test}$ ./...",
        "debug": "den go --port ${port} test ${file} ${test}"
    }
}
```

Full-stack Go server + Chrome frontend in one debug session (`den debug join`):

```json
{
    "command": "den debug join --port ${port} --no-page -- den go --port {port} ./cmd/server -- den chrome --port {port} --url http://localhost:8080/"
}
```

Arguments after the target (e.g. `den go --port {port} ./cmd/gm server`) are
passed directly to the Go program without needing `--`, which keeps `den go`
compatible with `den debug join`.

## Commands

```sh
# Debug a package or file (defaults to current directory; *_test.go runs in test mode)
den go --port P [--root DIR] [--wd DIR] [--build-flags FLAGS] [--env K=V] [--stop-on-entry] [target] [-- args...]

# Debug Go tests (optionally a single test name)
den go --port P [opts] test <file-or-pkg> [TestName] [-- args...]

# Debug an already-compiled Go binary
den go --port P [opts] exec <binary> [-- args...]

# Attach to a running Go process
den go --port P [opts] attach <pid>
```

- If `target` is a `.go` file inside a non-`main` package, `den go` falls back
  to `--root` when `--root` has a `package main`, so pressing F5 from any file
  in the repo starts the app.
- Pressing F5 on a `*_test.go` file automatically launches `dlv` in `test` mode.

## Features

- **Breakpoints**: line breakpoints (verified/adjusted to executable lines),
  conditions, hit counts (`5`, `>= 5`, `% 5`), and logpoints.
- **Stepping**: Continue (F5), Step Over (F10), Step Into (F11, including Go
  stdlib and `GOMODCACHE` files), Step Out (Shift-F11), Pause (F6), and Run to
  Cursor (Ctrl-F10).
- **Goroutines**: every stopped goroutine in workspace code appears in the Call
  Stack panel as `Goroutine <id>` so you can switch between them.
- **Variables, Hover, Watches & Console**: locals, function parameters, package
  globals, paginated expansion of large slices/maps/structs, expression
  evaluation (`len(s)`, `u.Method()`, `call fn()`), and live variable editing
  (double-click in Variables or `x = 5` in Console).
- **Panics**: enabling *Uncaught exceptions* breaks on `runtime.fatalpanic` and
  `runtime.throw` and surfaces the stop as an exception.

Set `DEN_GO_TRACE=1` to log every DAP message to stderr.

## Limits

- `jump` (Set Next Statement) and `inspect` are not supported by Delve.
