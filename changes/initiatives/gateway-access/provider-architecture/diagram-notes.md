# Reading the provider diagram

[Full SVG](implementation-diagram.svg) · [PNG preview](implementation-diagram.png) · [Design](../design.md#provider-architecture) · [Source audit](../gateway-audit.md)

Read down the left and up the right. The boxes represent responsibilities
inside one Wyrd server. Only the client and supplier sit outside it.
[Gateway architecture](../../../active/gateway-architecture/design/notes.md)
applies the structure to today's providers. The [roadmap](../roadmap.md)
assigns new suppliers to spec 2 and managed access to spec 3.

1. The server authenticates the caller. The plan filters candidate targets.
   The server authorizes and admits work before the engine dispatches it.
2. The engine owns pins, deadlines, cancellation and retry safety.
   [Direct dispatch](../design.md#direct-provider-dispatch) calls the concrete
   `HttpProviderDispatch` async method once per dispatched attempt. The
   production path carries no provider trait object or erased dispatch future.
   Scripted test fixtures are outside this diagram.
3. One attempt uses one provider. The [target layout](../../../active/gateway-architecture/design/notes.md#gateway-source-layout)
   uses `snapshot/` for prepared configuration, `routing/` for eligible
   targets, `engine/` for the single attempt loop and `adapter/` for direct
   dispatch. The `providers/` bindings select compiled behavior per operation.
   Tests also use static selection. Provider identity determines the credential,
   destination, price lookup and restrictions. The row below the bindings shows
   `protocols/` owners. Gemini and Vertex share Google conversion while
   Gemini Decisions stays exclusive to Gemini. Compatible targets reuse
   OpenAI conversion with their own credentials and pricing identity.
   Green labels show future built-ins. Each model still has its own qualified operations.
4. Skald owns wire types, credential application, network transport and decoding.
   Follow the [provider integration pattern](../../../active/gateway-architecture/design/notes.md#how-to-add-a-provider)
   for each operation. A provider can reuse a protocol, vary just one rule
   or use a different wire format while sharing the same attempt loop.
5. Each protocol converts its own events and usage. The shared adapter
   relays native frames or translated responses in the caller's dialect.
   The server settles usage once and queues evidence for background recording.
   Bifrost stores evidence. The diagram omits payment processing, catalog
   refresh and credential preparation outside this request path.

The diagram follows the [provider design](../design.md#ownership-and-interfaces).
It uses the repository's [console palette and typography](../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md).
