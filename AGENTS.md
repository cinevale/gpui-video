# Developing Cinevale (Rust)

Rules for anyone, person or agent, changing this repository.

This is the Rust implementation of Cinevale: a separate program, written new, with the same behaviour and design rules
as the C++/Qt app (`github.com/cinevale/cinevale`, whose `docs/features.md` is the behaviour spec). The C++ app's rules
came from real bugs (crashes from callbacks that outlived their objects, a room takeover, imports that deleted or
stranded files, a window frozen for seconds, servers open to the whole network, fixes that caused new bugs). Rust
removes some of those classes; these rules keep the rest from coming back. When a rule and a deadline disagree, the
rule wins; when you can't follow one, say so, and say what wasn't checked.

**Priorities, in order:** correctness, security, memory safety, data integrity (never lose or touch the user's files),
concurrency safety, reliability, performance, maintainability. Never trade an earlier one for a later one.

---

## 1. Workflow

- Work on a branch named for the change, from the current `main`. `main` is protected: changes reach it only through a
  pull request (squash or rebase; linear history), after CI is green.
- Commit and push only when asked. Never force-push, rewrite published history or delete a remote branch without
  asking; when asked, `--force-with-lease` against the exact commit expected.
- Every command that creates or rewrites a commit runs with `TZ=UTC`; check `git log -1 --format='%ad | %cd'
  --date=iso` shows `+0000` twice before pushing. Commit with the configured no-reply identity only.
- Commit messages: a plain subject saying what changed for the user, a body saying why. One concern per commit; commit
  only the change's files, named explicitly. Never commit build output, secrets, local notes or `handover/`.
- Never install software on someone's machine; say what to run. Never touch the user's data (`~/.cinevale`, their
  config and keys) or their running app; test in a scratch `CINEVALE_HOME`.

## 2. Before writing code

- Read the code you change and everything that calls it (`cargo` + `rg` for callers; find every implementor of a trait
  you change).
- Write down, in one line where the code can't say it: who owns this value, which thread or task touches it, what
  cancels it, what state it may be in after a crash.
- Check the trust boundary (section 5), the scale (section 9), and the way out (what happens if the app quits, the
  network drops or the user stops halfway).
- Reuse what's here before adding anything. **No new dependency without a reason written in the pull request**: what
  it does, why the standard library or an existing dependency can't, its licence (GPL-3.0-compatible), its
  maintenance, and whether it's pure Rust. Prefer pure Rust; a C dependency is said out loud.

## 3. Build features and crates

- Every optional part is a Cargo feature, off unless chosen; a default build is the player alone. Code for a feature is
  left out of builds without it (`#[cfg(feature = "...")]`), not just hidden.
- One crate per part with a narrow public API (rooms, torrents, video, library, voa, cast...); the app crate wires them.
  Crate boundaries follow trust boundaries: a parser of untrusted input lives in a crate with no I/O.
- Our forks of other projects (`cinevale/peeroxide`, `cinevale/rqbit`, `cinevale/gpui`) are git dependencies pinned to
  an exact `rev`, never a branch. Changes to them follow that project's own rules and are offered upstream.

## 4. Code quality (enforced in CI; none may be turned off to get a change through)

- `cargo fmt --check` clean.
- `cargo clippy --all-targets --all-features -- -D warnings`, with `clippy::pedantic` warnings reviewed (allow a lint
  only per item, with a reason). Workspace lints deny at least: `unwrap_used`, `expect_used` and `panic` outside tests
  and `main` setup, `todo`, `dbg_macro`, `unimplemented`, `cast_possible_truncation`, `indexing_slicing` in parsers of
  untrusted input.
- **No panics on reachable paths.** Every fallible call returns a typed error (`thiserror` in libraries; `anyhow` only
  at the app's top level). `unwrap` is allowed only where the invariant is proven on the line above, with a comment.
- **`unsafe`:** forbidden by default (`#![forbid(unsafe_code)]` in every crate that doesn't need it). Where needed
  (OS and GPU interop, FFI): the smallest possible block, a `// SAFETY:` comment saying exactly why it holds, wrapped in
  a safe API, and covered by a test; run those crates' tests under Miri where Miri supports them.
- `cargo deny check` (licences: GPL-3.0-compatible only; advisories; duplicate versions; banned crates) and
  `cargo audit` clean.
- Comments say why, in one line, where the code can't. Keep them true when the code changes.
- Make the smallest change that does the whole job. Fix the root cause once, in the shared code.
- Public items have doc comments; examples in docs compile (`cargo test --doc`).

## 5. Security

Assume every input that crosses a boundary may be malformed or hostile, however it arrived, and even if it parsed.

**Trust boundaries:** room peers, the network (TMDB, iptv-org, logos, streams, the video site), the user's indexers
and clients (Prowlarr, Jackett, qBittorrent, SABnzbd, NZBGet), devices on the local network (Cast/DLNA TVs, mDNS/SSDP,
anyone reaching a listening port), torrent peers, media files themselves, extensions, other users on the computer.

- **Room peers** send IDs, never URLs or paths, validated on both sides. **Room protocol claims** (takeovers,
  elections, rosters, tickets) are checked against the current state, not only their signatures. A change to who may
  become host gets a test that tries the attack.
- **Network replies** are capped in size as they arrive (never read whole then checked), parsed defensively, and every
  ID is validated before it reaches a path. Strip line breaks from anything that becomes a header; make names safe
  before they become file names.
- **Redirects** are never followed blindly: unprompted requests go only to public hosts, checked again after each
  redirect; requests carrying a secret don't follow redirects to another host.
- **Listening sockets** bind no wider than needed, check who connected first, cap links per peer, and time out silent
  links. Local sockets live in the owner-only app home.
- **Secrets** live only in the app's config under `AppHome`, owner-only; never logged, printed or shown. Every error that
  may carry a URL goes through a scrubber. In tests and tools, print a key's length, never the key.
- **Files:** everything the app saves lives under `AppHome`, written atomically (write beside, `fsync`, rename).
  **Never delete or overwrite a file the app didn't create and record as its own.**
- SQL is always parameterised. No shell commands built from untrusted text. TLS is verified (rustls), except where a
  protocol makes it impossible, documented.
- **Parsers of untrusted input get a fuzz target** (`cargo fuzz`), run in CI for a fixed time, with any crash turned
  into a regression test.

## 6. Ownership, lifetimes and callbacks

Rust prevents use-after-free in safe code; it doesn't prevent a task outliving the state it reports to, a callback
from C into freed memory, or a leak through a reference cycle.

- **Every spawned task or thread has an owner** that cancels and joins it (structured concurrency: a handle stored in
  the owner, cancelled in `Drop` or on stop). No detached tasks; no thread runs on after `main`.
- **Results of work that can be overtaken** (a search, a probe, a load) carry a generation number; anything that
  cancels it bumps the number, so a late answer is dropped.
- **After stop or close, re-check state before acting**: the session, device or connection may be gone.
- **FFI callbacks** (mpv, FFmpeg, OS media APIs) are unhooked before the object they point to is freed, and the
  freeing order is part of the design, written next to the fields (Rust drops fields in declaration order).
- No `Rc`/`Arc` cycles: weak references back to owners.
- Lookups don't insert; don't hold references into a collection across code that may change it.

## 7. Threads, async and the UI

- **The UI thread never blocks**: no file walks, whole-file reads, big parses, network waits, locks held across I/O,
  or anything that grows with the library. Long work runs on a worker or an async task and reports back through a
  channel.
- **Channels are bounded**, with a stated policy when full (drop oldest, drop newest, or apply backpressure).
- **Long work can be stopped**: copies go in chunks into a `.part` file, renamed into place when complete, checking a
  stop flag between chunks; blocking reads take a cancellation token. A stop leaves nothing half-written.
- No lock held across `.await`. Prefer message passing to shared mutable state; where state is shared, document the
  lock order.
- Writes and deletes of the same file go through one ordered queue.
- The database is touched from one place; workers do files and parsing.

## 8. Errors and data integrity

- **Check every result.** A `Result` is never ignored (`let _ =` needs a comment saying why it's safe).
- **Never report success for a partial result.** "Imported" means every file linked; "saved" means written and synced.
- **Every intermediate state survives a crash**: a state like `importing` or `downloading` is resumed or cleaned up on
  the next start; nothing stays stuck.
- **Migrations and multi-step writes are all-or-nothing** (a transaction, marked done only after commit).
- **Destructive steps come last and only on success.**
- **Nothing is dropped silently**: an action that can't run now is queued and retried, or refused with a message.
- **Errors shown to the user say what happened and what to do**, never internals or a key. Retries are bounded and only
  for idempotent actions.

## 9. Performance and scale

Write for the big case: thousands of titles, a series with 750 episodes, folders of thousands of files, 1,000
releases from 20 indexers, hundreds of torrents, slow network drives, 4K HDR video.

- No query, stat or path resolve per item in a loop; no n × m work without a lookup table.
- Anything the UI reads every frame is cheap and cached; invalidated when its data changes.
- Write and notify only on change.
- Video: hardware-decoded frames reach the screen with no copy where the platform allows; frame timing is measured
  (dropped frames, judder at 24 fps on 60/120 Hz) on the reference files.
- **Measure before and after** with real numbers on a realistic case; benchmarks (`criterion`) for hot paths. Never
  present an estimate as a measurement.

## 10. Testing: required checks

A change isn't done until it has been seen working the way a user would see it, and these have run. Say plainly
which ran, what they showed, and what wasn't checked.

**For every change**
- `cargo fmt --check`, `cargo clippy ... -D warnings`, `cargo test --workspace --all-features`, `cargo deny check`.
- The part's own suite, and seeing it work in the running app (screenshots looked at, not assumed).

**Required kinds of tests**, not only the happy path:
- **Interruption:** quit, stop or a dropped connection in the middle (mid-import, mid-transfer, mid-handshake), and
  the next start after a crash (`kill -9` tests where a process is involved).
- **Scale:** the big cases from section 9.
- **The user's own data being there:** files already at the target name, an existing library, settings that can't be
  saved.
- **Hostile and odd input:** oversized replies, redirects to local addresses, IDs with path characters, a stranger
  connecting, a peer replaying old signed data; fuzzing for parsers.
- **Error paths:** each failure the code handles is made to happen once and its message looked at.
- **Interop against the reference implementation** for anything wire-compatible: Bare/hyperswarm for rooms,
  libtorrent for torrents, the C++ app's behaviour for the player. Same inputs, both sides, compared.
- **Property tests** (`proptest`) for encoders/decoders and anything with an invariant (round trips, ordering).

**Bug fixes:** every fix gets a regression test that **fails without the fix and passes with it**. Run it both ways and
say so. If a bug truly can't be reproduced in a test (a race, real hardware), say why, and test the rule in isolation.

**Tests themselves:** offline and deterministic by default (pretend services, local peers, recorded replies), in a
scratch home, **waiting on state, never fixed sleeps**. Network tests against the public internet are opt-in and
marked. When a test fails, find out why before changing anything: name a flaky test's cause (load, a race, a missing
wait) and fix it; never weaken or delete a check to make it pass.

**Measurement discipline** (each of these once produced a wrong conclusion here):
- Rebuild, and confirm the crate recompiled, before measuring.
- Compare against a real baseline in alternating runs with the same harness.
- Know the reference's quirks before blaming the code under test.
- Verify agent reports and search results against the code (file:line) before relying on them.

## 11. Reviewing fixes

- A fix gets the same scrutiny as new code. If it changes ownership, threads, timing or who may do what, list the
  invariants the old code relied on and check each still holds.
- After fixing a security finding, re-run the original attack and its obvious variants.
- After a change, re-check earlier findings in the same area.

## 12. UI (GPUI)

- The interface is identical to the Qt app, rebuilt from references (`Theme.qml` tokens in one theme module, the QML
  for layout and behaviour, screenshots of the Qt app); every screen compared side by side before it's done.
- Don't take keyboard focus while someone is typing. A dialog closes when its owner hides, tells the user's own
  dismissal apart from a programmatic close, and stays open saying why when its action fails.
- Long work started from the UI is asynchronous and every waiting state has an end, including "nothing found".
- Counts are spelled out per number; every user-visible string is translatable.

## 13. Names and wording

- Never write the name of the web-video site anywhere; say "web video" or "the video site". Never name other
  streaming services, even as a design reference.
- Cinevale is GPL-3.0, source only: no prebuilt binaries or store releases. It ships no indexers and suggests none.
- UI text is short, plain and specific: say what happened and what to do next.

## 14. Docs

When behaviour changes, update the README (one line per feature), the features doc (what it does, where data is
stored, security notes), the build doc (building, tests), and the decision record in `rust-plan.md` for any library
choice.

## 15. Definition of done

Before saying a change is done, every line here is true, or the exception is said out loud:

- [ ] On its own branch from the current `main`; only the change's files touched.
- [ ] Callers found; owner, thread/task, cancellation and crash state checked and written where the code can't say it.
- [ ] Inputs from every trust boundary validated; replies capped; no secrets logged; no user file touched that the app
      didn't record as its own.
- [ ] No panics on reachable paths; every `unsafe` minimal, explained and tested; every task owned and joined.
- [ ] Nothing slow on the UI thread; long work stoppable; no lock across `.await`.
- [ ] Every result checked; no partial success reported; intermediate states recover after a crash.
- [ ] Works at the big size; measured if it's a performance change.
- [ ] fmt, clippy `-D warnings`, tests, `cargo deny` all pass; the part's suite and interop tests pass; fuzz targets
      run for new parsers.
- [ ] A regression test for each bug fixed, seen failing without the fix and passing with it.
- [ ] Interruption, scale, the user's own data, hostile input and error paths tested where they apply.
- [ ] Seen working in the app (screenshots looked at).
- [ ] Docs updated.
- [ ] What wasn't checked is written down and told to the maintainer.
- [ ] Commits in UTC with the no-reply identity and a plain message; pushed only when asked; into `main` only through
      a pull request.
