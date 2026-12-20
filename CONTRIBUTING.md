# Contributing to Lumen-SWF

Lumen-SWF is maintained by one person. These rules keep pull requests small enough for me to review and safe to ship: every merge to `main` publishes a release straight away, so a PR has to be ready to ship as it is.

## Before you start

- Bugs and small fixes: open a PR, or an issue if you're not sure it's a bug.
- Large features, new subsystems or anything that changes existing output: open an issue first and describe the plan. I'd rather agree on the shape before you write a lot of code.
- Security problems: see [SECURITY.md](SECURITY.md). Don't open a public issue.

## Building

Requires Rust (stable) and Node 20+.

```
npm ci
npx tauri dev
```

The CLI alone:

```
cargo build --release -p lumen-cli
```

The binary is `target/release/lumen-swf-cli`.

## Tests

CI only builds the MSI and the CLI. Tests run on your machine, and a PR is expected to pass them before it's opened.

Install [cargo-nextest](https://nexte.st), then:

```
cargo nextest run --release -p lumen
```

If you change the CLI, run `-p lumen-cli` as well.

### The corpus

Most of the suites, including the JPEXS fixture suites, read the JPEXS FFDec source tree at `corpus/`. Fetch it at the tag the fixtures were made from:

```
git clone --filter=blob:none --branch version26.4.0 https://github.com/jindrapetrik/jpexs-decompiler.git corpus
```

The suites read `corpus/libsrc/ffdec_lib`. Without it they print `test corpus not found; skipping` and pass anyway, so a green run without the corpus tells you nothing. If you see that line, the run doesn't count.

### The fixture suites

The AS3 and AS1/2 decompile fixtures print a pass count instead of failing:

```
cargo nextest run --release -p lumen --success-output immediate fixtures
```

Each suite prints a line such as `AS3 decompile fixtures: 369/369 pass` and the path of a report that lists every failing case with the expected and actual output. Compare the counts with `main`: a PR must not lower any of them. To work on one AS3 method case, set `AS3_CASE` to part of its name.

## Pull requests

1. A PR must compile and pass CI.
2. Existing output stays byte-identical to `main`: decompiled AS3 and AS1/2, p-code, export files, assembled and compiled bytes, `replace` results, and CLI stderr and exit codes. If your PR changes any of them, say so in the PR description, show a before and after, and say why the new output is right.
3. JPEXS FFDec 26.4 is the reference for decompiled code and p-code. A difference from it is a bug, unless it's discussed and agreed in an issue. For the compiler, the reference is mxmlc.jar from Flex SDK 4.8.
4. One topic per PR. Unrelated fixes, refactors and formatting go in their own PRs, even small ones.
5. Large features are discussed in an issue first and split into PRs I can review one at a time. Each PR should build, pass the tests and be useful on its own.
6. Don't weaken the tests. Don't add `#[ignore]`, remove cases, loosen comparisons or lower expected counts. Changing an expectation in `crates/lumen/tests/fixtures/*.json` is an output change under rule 2.
7. No new dependencies without a reason in the PR description: what it does, and why the standard library or an existing dependency won't do.
8. Don't change the version in `src-tauri/tauri.conf.json`, `package.json` or any `Cargo.toml`. I set the version myself, and CI fails a PR that changes it.

### Checking parity with main

Build the CLI from upstream `main` and from your branch, and run the same commands on corpus SWFs. In a fork, add the remote once with `git remote add upstream https://github.com/AallynReed/Lumen-SWF.git`.

```
git fetch upstream
git worktree add ../lumen-main upstream/main
cargo build --release -p lumen-cli --manifest-path ../lumen-main/Cargo.toml
cargo build --release -p lumen-cli
../lumen-main/target/release/lumen-swf-cli export corpus/libsrc/ffdec_lib/testdata/as3_new/bin/as3_new.flex.swf out-main --kinds scripts
target/release/lumen-swf-cli export corpus/libsrc/ffdec_lib/testdata/as3_new/bin/as3_new.flex.swf out-branch --kinds scripts
git diff --no-index --stat out-main out-branch
```

Repeat with `--pcode`, and with the `export`, `pcode`, `as3`, `as2` or `replace` commands your change touches. For errors, compare stderr and the exit code of both binaries on the same input. Any difference belongs in the PR description.

## Commits

- Subjects are a few plain words saying what changed, such as `Fix AS3 replace panics on dead jumps`. No `feat:` or `chore:` prefixes.
- One logical change per commit. Keep refactors apart from behaviour changes.
- No generated trailers or tool signatures in commit messages.

## License

Lumen-SWF is GPL-3.0-or-later, and so are contributions to it. Code ported from another project must have a GPL-compatible license, and gets an entry in [NOTICE](NOTICE).
