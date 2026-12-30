# Contributing to Vitral

Thanks for helping. This page says how to send a change and what we ask of it.

Everyone taking part in this project is expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Before you start

- For a bug, open an issue with the steps to reproduce it and what you expected.
- For a new feature or a change in behaviour, open an issue first. It saves you from writing
  code we cannot merge.
- For a security problem, do not open an issue. See [SECURITY.md](SECURITY.md).

## Development setup

You need Rust (stable), Docker and, for the client tests, Bun. The backup tests also run
`pg_dump` and `pg_restore`: version 17 (the server's) must be in your `PATH`.

```bash
docker compose up -d postgres
export DATABASE_URL=postgres://vitral:vitral@127.0.0.1:54329/vitral
cargo test
(cd cli && bun install --frozen-lockfile && bun test)
(cd client && bun test)   # needs cli/ installed first
(cd components/members && bun test)   # after the cli install; starts target/debug/vitral
(cd apps/stripe && bun test)          # same; no call to Stripe
(cd apps/openai && bun test)          # the OpenAI app; same; no network and no real key
(cd apps/resend && bun test)          # the Resend app; test/resend.test.ts alone needs no engine
```

The tests in `tests/` are the contract. A change in behaviour comes with a test that fails
without it.

Most integration tests are modules of one binary, `tests/it/main.rs`: a new test file goes in
`tests/it/` with a `mod` line in `main.rs`, and `cargo test --test it <file>::` runs just that file.
A test that writes the process environment (`std::env::set_var`) or global engine state that
another test reads needs its own process: it goes in its own file in `tests/`, or in a group that
shares that environment and one lock (`tests/it_auth`, `tests/it_admin_data`, `tests/it_admin_off`).
The doc comment of each `main.rs` says what its tests may share.

CI runs the tests with `cargo nextest`, which runs tests of several binaries at once: a file of its
own does not keep a test apart from the others. A test that must not run next to other tests because
it depends on database-wide state (advisory locks held by hand, the exclusive scope), on
cluster-wide roles or on the shared `public` schema also needs an entry in `.config/nextest.toml`.

## Sign your commits (DCO)

Every commit must carry a `Signed-off-by` line. With it you certify the
[Developer Certificate of Origin 1.1](https://developercertificate.org/): that you wrote the
change, or otherwise have the right to submit it, under this project's license.

```bash
git commit -s -m "fix: describe the change"
```

The line must use your real name and an email you can be reached at:

```
Signed-off-by: Ada Lovelace <ada@example.com>
```

Forgot it on the last commit? `git commit --amend -s --no-edit`. On several commits:
`git rebase --signoff main`. A check on each pull request fails if a commit is not signed off.

There is no contributor license agreement to sign.

## License

Vitral is licensed under the [GNU Affero General Public License v3.0 only](LICENSE). Your
contributions are accepted under the same license, except for a change limited to these MIT
packages, which stays under MIT: `client/` (`@vitral-dev/client`), `client/auth/`,
`client/orgs/`, `ui/auth-ui/`, and `cli/` (`@vitral-dev/cli`). Copy-in typings and templates under `scenes/` and `templates/`
are also MIT. `ui/data-browser` and `ui/console-core` stay under AGPL-3.0-only.

## Pull requests

- Keep each pull request to one change.
- Run `cargo clippy --all-targets` and `cargo test` before you push.
- Say what changed and why in the description, and how you tested it.
