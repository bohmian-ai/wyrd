# Logs

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.


Keep the current keyset list and plain timeline query. Each open facet reads
one field with GROUP BY, count and LIMIT 11. Preserve severity ordering from
max(severity_number). Service and severity are proposed default-open facets:
initial budget is therefore 4 reads, not 2. Body predicates run after whatever
pruning the selection permits; no new full-text index is proposed.


## Readiness

This page preserves the existing decisions and remaining SQL work. Where only
a query shape or algorithm is recorded, the concrete statement still needs to
be recorded and agreed here before implementation. The OpenObserve direction
is settled; completing SQL detail does not authorize redesigning the page.
