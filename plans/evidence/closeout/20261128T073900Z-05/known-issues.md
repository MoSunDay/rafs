# Known issues and preservation limits

1. 20261128T011610Z-03 is retained only as a stale/invalid historical source. Its pre-existing manifest/index already disagree with its stabilized tool set; finalizing the initializer changes source tool bytes again. No old raw log, heads or SHA256SUMS is refreshed or resealed.
2. raw00 captures every historical path, file hash, per-run before digest and Git state before destination creation. Registered archive/common/final checks compare current bytes and print after digests.
3. execution-heads.json is internal tamper evidence, not an external trust anchor. Colluding rewrites require outer Git or independent anchoring to detect.
4. raw06 is an executor-prepared boundary, not independent review. No reviewer identity or signature is invented. External review and outer commit/tree remain pending.
5. Archival PASS does not execute product builds/tests, provide M0, or advance T/E/G0-G6/GA/release. No schedule, RPO, RTO or cohort is asserted.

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
