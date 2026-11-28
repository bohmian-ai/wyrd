# Dashboards: stat strip

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.


One plain bucketed read supplies the sparkline and one whole-range read the
tile. Preserve each stat's filters, currency grouping and population. For
trace-scoped stats preserve existing child-span membership semantics; do not
replace Binds.roots with a direct root filter as an incidental simplification.

Keep helper ownership until the final caller is migrated. Delete packed
statQueries decoding only when its replacement is connected and verified.
No total percentile is calculated from the sparkline's percentiles.


## Readiness

This page preserves the existing decisions and remaining SQL work. Where only
a query shape or algorithm is recorded, the concrete statement still needs to
be recorded and agreed here before implementation. The OpenObserve direction
is settled; completing SQL detail does not authorize redesigning the page.
