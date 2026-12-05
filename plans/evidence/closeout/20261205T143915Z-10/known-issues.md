# Known issues registered 20261205T143915Z-10

Registered at initialization, before any stage execution; sealed by SHA256SUMS at the index stage. This run is a formal_evidence=false governance closeout: it registers a fresh-run attempt from the current head and does not repair or inherit any historical run as current evidence.

1. run-09 (20261204T160556Z-09) finish pin/publication artifacts were not migrated from its sealing host: that historical finish authentication is not reproducible on this host; content-level identity of the sealed -09 tree was verified instead. This run performs its own in-workspace controlled finish and migrates the resulting pin/publication artifacts.
2. A umask 0o077 materialization on this host once drifted working-tree modes away from recorded values; modes were restored to the recorded 493 (0o755) directories and 420 (0o644) files via the git index with zero content changes (reconcile counter-evidence).
3. The run-09 controlled-finish receipt remains at /tmp/closeout-receipt.json and is intentionally not committed to the repository.
4. T01-T27 0/27, E01-E27 0/27, G0-G6 0/7, G0 blocked, release not ready - all unchanged by this run; no Gate, GA, or external review advancement is implied.
