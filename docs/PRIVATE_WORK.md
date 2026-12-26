# Public development and private research

The public repository contains the existing open-source implementation,
maintenance, reproducibility tools and permissioned evidence. New potentially
proprietary designs, experiments, results, customer material and invention
records belong in a separate local workspace **outside this checkout**.
Do not upload them to issues, PRs, CI artifacts or Pages. A local directory is
not a backup service or an access-control boundary against other local users.

Public maintenance does not reclassify private research for publication.
Before disclosing any new design or result, the project owner must explicitly
classify the specific material for release. No automated test establishes
novelty, patentability, ownership, valuation or permission to disclose.
Existing public history remains public; these controls do not retract it or
change its existing licenses.

## Before each public push

1. Keep private work outside the repository. Avoid copying it into a branch
   even temporarily: deleting it later does not remove it from Git history.
2. Stage **explicit public paths**, then inspect `git diff --cached` and run
   `python3 scripts/check_public_boundary.py`. Do not use blanket staging when
   private material may be present.
3. Before pushing, fetch current `origin/main`, integrate changes as described
   in [CONTRIBUTING.md](../CONTRIBUTING.md), and run
   `python3 scripts/check_public_boundary.py --base origin/main`. This inspects
   every outgoing commit tree, including files deleted in a later commit.
4. Review the actual content, commit messages, PR text and artifact inputs.
   A passing path check cannot distinguish an invention from ordinary code.
   Only publish owner-cleared content; keep unclassified work local.

The index/range guard rejects path components named `private`, `.private`,
`aether-private`, `proprietary`, `confidential`, `customer-data` or `inventions`
(case insensitive), and `.env` / `.env.*` names. Ignore rules reduce accidental
staging; the guard also detects files added with `git add -f`. Reserved names
are intentionally conservative, including environment example files.
The CI job is a merge check **after a push**, not protection against the first
upload. The local review and outgoing-history check must happen first.

Use separate, access-controlled storage and backups for confidential work.
Do not treat an unpushed public branch or an ignored folder as private storage.
