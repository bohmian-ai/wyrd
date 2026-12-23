# Verification engine architecture

Open [the interactive diagram](architecture.html) offline or embed the
[architecture SVG](implementation-diagram.svg). Use **Save SVG** to export
any selected view. The [design](../engine.md) defines ownership. The
[storage record](../notes.md) defines the two ordered commits.

The server box groups the split host crates. `wyrd-server` composes
resources and `wyrd-server-verification` binds them to `vala-verify`.
Plum arrows in the architecture view show Rust dependencies. The dashed
citrus arrow shows calls through injected capabilities. The two storage
nodes sit behind server adapters. The flow views label logical participants
and omit those adapters for space. In those views citrus arrows start at
the engine. Read the rows from top to bottom.

The recording adapter owns outbox item counts and byte limits. It admits a
complete direct recording immediately or refuses before effects.

The engine selects and constructs executors. The Agent execution view
shows one optional Python tool call. Only server-owned infrastructure
can grant access. The Agent adapter invokes Skald. It has no dependency
on the parent engine. The overview omits transitive libraries and the
server's existing drift scoring resource.

The figures describe a finalized design. They make no implementation or
performance claim. The recovery example assumes a selected model answer.
An external call made before selection can repeat.
