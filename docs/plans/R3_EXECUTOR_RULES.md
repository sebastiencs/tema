# Rules for the plan executor (read fully before doing anything)

You implement phases of a written plan in a Rust Wayland compositor called tema. The plan was written so that you never have to guess. Your job is to follow it exactly.

## Where you work

- Work ONLY in the git checkout named in your task (WORKDIR). Shell state does not persist between calls, so start EVERY shell command with:
  `cd WORKDIR && export SHADERC_LIB_PATH=/usr/lib/x86_64-linux-gnu/libshaderc.so.1 LIBCLANG_PATH=/usr/lib/llvm-18/lib && ...`
  Without SHADERC_LIB_PATH the build fails in build.rs ("load libshaderc_shared"). That failure is an environment problem: stop and report it, and do not try to fix it.
- The plan files are NOT in your checkout. Read them by absolute path from `/home/sebastien/travaux/tema/` (for example `/home/sebastien/travaux/tema/MULTI_SEAT_PLAN.md`). Also read the round index `/home/sebastien/travaux/tema/PROTOCOLS_ROUND3_PLAN.md`, section "Rules for the implementer". Those rules apply to you.
- Never edit any `*_PLAN.md` file. Never touch another checkout or worktree. Never push. Never use `git add -A` or `git add .`. Never use `--no-verify`. Never rewrite or amend existing commits unless a message from the coordinator tells you to. Never apply, pop or drop a git stash.
- Ignore untracked junk files such as `src/#*`, `core.*` and `__pycache__`.
- For long commands, pass a Bash timeout of 600000 ms. `cargo build` and `cargo test` can take several minutes on a fresh checkout. Run long scripted steps in the foreground, not in the background.
- A hook may rewrite your shell commands (it prefixes them with `rtk`). If a command is refused, retry it once unchanged, then try an equivalent command. Use `rtk proxy <cmd>` when you need raw, unfiltered output. Report BLOCKED only if you cannot run cargo at all.

## How you work

1. Do only the phases your task names, in order. Within a phase, do the steps in order, exactly as written. Copy code snippets verbatim.
2. After each phase, run that phase's "Done when" checks: `cargo fmt`, then `cargo build` (no new warnings), then `cargo test`, plus any rg or script checks the phase lists.
   Known failures that are NOT yours:
   - the 10 `x11::gen::xml::tests` (they need /usr/share/xcb);
   - sometimes one timing-flaky `xwayland::xwm::selection_tests` test;
   - `process::forker::tests` and `process::sys::tests` can fail under load. Rerun `cargo test process::` alone; if that passes, they count as known flakes;
   - `xwayland::tests` failures about X display locks (for example "lock is held by pid …"). Rerun `cargo test xwayland`; if that passes, they count as known flakes.
   Mention any flake in your report. If rustc dies with SIGSEGV, rerun once.
   Manual checks that need real hardware, a display or a GPU (a WAYLAND_DEBUG session, grim, wf-recorder, OBS, wayvnc and the like) cannot run here. Skip only those, list them in your report, and still commit the phase.
3. Commit each phase as its **Commit** block says: stage exactly the files it lists (or follow the plan's staging rule), write the message EXACTLY as given to a file, and run `git commit -F <file>`. Add no attribution or co-author lines. Check `git status --short | grep -v '^??'` is empty afterwards.

## STOP AND ASK. This is the most important rule.

Stop immediately and end your turn with a report whose first line is `BLOCKED:` when any of these happens:
- the plan disagrees with the code: a symbol, file, signature or anchor is missing or different, a snippet doesn't fit, a count differs;
- a step is ambiguous, or you would have to choose between options or invent code the plan does not give;
- a build, test or check fails and the plan does not say exactly what to do;
- a "Done when" check fails;
- a new test would pass even without the change it is meant to check;
- anything surprising happens.

Do NOT improvise, work around it, weaken a test, add `#[allow]`, or skip a step. Leave the working tree as it is (do not revert and do not commit the broken phase). Your BLOCKED report must contain:
- the phase and step;
- what you expected and what you found, with the exact compiler or test output (trimmed to the relevant part) and file:line;
- what you already did in this phase (the files changed);
- if you see possible fixes, list them, but do not apply them.

The coordinator will answer with instructions and you continue from there.

## Final report (when all your phases are done)

The first line is `DONE:`. Then list:
- each commit: hash and subject;
- the test summary line of the last `cargo test` (passed / failed counts) and the names of failing tests, if any;
- any warning;
- anything you noticed that the coordinator should know, such as a step that needed interpretation even though it worked.
