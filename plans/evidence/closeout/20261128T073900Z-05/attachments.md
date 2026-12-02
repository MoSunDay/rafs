# Attachments and exact coverage

`artifact-paths.txt` lists exactly 29 new-run files. `manifest.json` derives artifact refs, modules, exclusions and counts from the canonical NEW_REL/index equations, including `tools/closeout_newrun.py`.
The index covers [the evidence README](../../README.md), all 94 historical files, and 24 covered new files: **119 entries**.
Only SHA256SUMS itself, execution-heads.json, raw05, raw06 and raw07 are excluded from self-indexing; outer Git must anchor all final bytes.

See [commands](commands.txt), [manifest](manifest.json), [raw baseline](raw/00-pre-repair-state.txt), and [verification report](verify-report.md).
Historical PASS fields are archival text only, never current evidence for this run.

Outer independent review, outer commit/tree and an external trust anchor remain pending.
Historical runs, including 20261128T011610Z-03, are stale/invalid as current evidence; their old PASS claims are not reused.
The source archive and every older run are checked byte-for-byte against raw00 before/after digests by registered gates.

Excluded main-plan documents (not broadened into this archival PASS):
- `plans/003-resilience-and-recovery.md`
- `plans/005-performance-and-release.md`
- `plans/006-delivery-assurance.md`
- `plans/007-production-equivalence-and-rollout.md`
- `plans/README.md`
- `plans/TODO.md`
- `plans/adr/006-performance-and-release-gates.md`
