# Registry · Finding an exact Card

[Interactive mock](index.html) · [Product research and Card contracts](direction.md)

Find **Prompt / refund-policy @ 1.1.0**. Choose Prompt, type `refund` and press Enter. Include prereleases to see how `1.2.0-rc.1` differs from `1.2.0`. Open 1.1.0, then use **Back to list**. Check that the same four versions are still visible.

**The maintainer selected C.** Use this view when the user needs the whole width for data. The picker costs one additional control to maintain. It searches 13 fixed labels locally and changes the same single kind filter. Services and Experiments select existing kinds. Verifier follows Verify → Verifiers. Selecting All Cards clears the kind filter.

[Narrow](narrow.png)

## What the study covers

The [inventory owner](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/overview.md) specifies one bounded list read and static kind and status controls. The [existing screen](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/cards/CardInventory.tsx) supplies all six columns, UID copy, metadata filtering and exact navigation. Preserve 36px rows. Updated is a displayed timestamp. Registration order determines position.

These are local, fictional records. The sample fits on one 50-row page and includes no next cursor. Production retains cursor paging, URL restoration and authorization. The mock demonstrates plain names and `labels.team = "support"`, with an in-memory Back to list action. It does not emulate the server's complete filter language or browser history. The destination is an identity and metadata excerpt. Full detail layouts remain separate decisions.
