## What and why

<!-- What changed, why, and the issue it closes (e.g. "Closes #123"). -->

## How it was tested

<!-- Tests added or run. A change in behaviour comes with a test that fails without it. -->

## Checklist

- [ ] One change per pull request.
- [ ] `cargo clippy --all-targets -- -D warnings` and `cargo test` pass (and `cd client && bun test` if the client changed).
- [ ] Docs updated if behaviour or configuration changed.
- [ ] Every commit has a `Signed-off-by` line (DCO, `git commit -s`). See [CONTRIBUTING.md](https://github.com/vitral-dev/vitral/blob/main/CONTRIBUTING.md).
- [ ] No secrets, keys or tokens in the code, tests or logs.

<!-- Security problems: do not open a pull request. See SECURITY.md. -->
