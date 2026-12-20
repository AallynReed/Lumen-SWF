## What this changes

<!-- One topic. Link the issue if there is one. -->

## Output changes

<!-- Which existing outputs change (decompiled AS3 or AS1/2, p-code, export files, assembled or compiled bytes, replace results, CLI stderr or exit codes), with a before and after, and why the new output is right. Write "None" if nothing changes. -->

## How I tested it

<!-- Commands you ran, the fixture counts before and after, and what you checked by hand. -->

## Checklist

- [ ] It builds, and `cargo nextest run --release -p lumen` passes with the corpus at `corpus/libsrc/ffdec_lib` (no "test corpus not found; skipping" lines).
- [ ] The fixture counts are the same as on `main`, or higher.
- [ ] Existing outputs are byte-identical to `main`, or every change is listed above.
- [ ] Decompiled code and p-code match JPEXS FFDec 26.4, or the difference was agreed in an issue.
- [ ] No `#[ignore]` added, no test cases removed or loosened, no fixture expectations edited without a reason above.
- [ ] No unrelated changes. Each commit is one logical change with a plain subject.
- [ ] No new dependencies, or the reason is given above.
