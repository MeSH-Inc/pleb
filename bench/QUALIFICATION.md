# Qualifying an evaluation run

Each case records applicable hard checks in `tier0_observations`. A value of
`pass` or `fail` means the check produced a valid observation. Use `unknown`
for an attempted check without a usable result and `unattempted` for a check
that did not run. Omit a code only if that case is outside its population.
Every failed check also appears in `tier0_vetoes`. A veto in a legacy case
still fails the run. A legacy summary alone cannot certify a successful check.
All four `summary.tier0_checks` entries and every case-status count are required.

Use `python3 bench/scorecard.py --report-only REPORT...` for diagnostics.
The default CLI exits 1 for a veto or an incomplete qualification, 2 for
invalid evidence and 0 for a complete pass. Report mode allows an incomplete
result but preserves veto and validation errors.

Before a qualifying run, have a verifier review the required suites, arms,
case populations, eligibility and candidate provenance independently of the
results. Pin these in a JSON file using the `qualification_inventory` shape
shown by a diagnostic report. Use `--qualification-manifest FILE` on the
qualifying run. Each required suite maps each required pleb arm name to
its inventory. Compare the candidate binary and revision with the build
record and the expected cases with the frozen source fixtures. Do not
automatically copy the report under review into its own manifest.

The population digest covers sorted pairs of case ID and sorted eligible
veto codes. The conditions digest covers scorer version, split, tokenizer
and budgets. Both use `eval_contract.sha256_json`. The manifest must cover
all four vetoes. Missing arms, changed populations, stale reports, skipped
checks, unknowns and missing provenance keep qualification open. Individual
suite bounds are descriptive for synthetic or correlated panels. The sum
of counts across arms does not establish an independent sample size.

Keep sealed reports aggregate-only. They can contribute comparative metrics
without serving as case-level proof of a mandatory check. Live measurements
remain separate from hermetic regression checks.
