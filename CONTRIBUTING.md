# Contributing to Agent Skillstore

You’re welcome here. You don’t need to know the whole codebase or write code to help: a clear bug report, a tested example, or a documentation correction is enough.

## A good first contribution

Try reviewing, installing, or rolling back a sample skill. An improved example, actionable error message, or test for a versioning edge case is a great first contribution.

Start with the [disposable quickstart](docs/quickstart.md). The repo has both the Python app and the Rust preview under `rust/`.

If you’re not sure where to start, open an [issue](https://github.com/soulsteads/soulsteads-agent-skillstore/issues) with what you tried and what you’d like to change. For a small, obvious fix, it’s fine to open a pull request directly. For a larger design or behavior change, start a discussion in an issue before investing a lot of time.

## Send a pull request

1. Fork the repository and create a branch from `main`.
2. Keep the change focused. Include a test or docs update where it will help the next person.
3. Open a PR against `main`. Say what changed, why, and what you verified. Link the issue if there is one. A draft PR is fine, especially if you want feedback early.

Label which implementation you tested. If a behavior should match in both, explain the expected outcome on both sides and link tests or note what remains to check.

For a bug report, include the version or commit, the steps to reproduce, and what you expected instead. Use disposable data. Don’t post access tokens, private logs, or security-sensitive reproductions in a public issue; ask a maintainer how to share them privately.

## Check your change locally

For Python changes, use Python 3.11 or later in a virtual environment. Run the commands for the implementation you touched:

```sh
python -m pip install -e '.[dev]'
python -m pytest -q
cargo test --locked --manifest-path rust/Cargo.toml
```

You don’t need to run the whole CI matrix for a first PR. If you couldn’t run a relevant check, just say which one and why. See the [CI workflow](.github/workflows/rust-parity.yml) for the full setup. Contributions follow the repository’s [license](LICENSE).
