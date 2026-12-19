// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! The Vortex edition, layout registration and table strategy owned by Bifrost's storage.
//!
//! Wyrd writes Bifrost files with layouts whose wire contract it freezes under its own IDs, so a
//! Vortex upgrade cannot silently change how stored evidence decodes. Every owned layout is a
//! member of the [`WYRD_2026_11_0`] edition, which [`initialize`] registers and enables next to
//! the session's `core` edition. A reader whose session lacks these layouts refuses the file.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use vortex::array::dtype::DType;
use vortex::array::dtype::FieldPath;
use vortex::array::scalar_fn::session::ScalarFnSessionExt;
use vortex::editions::Edition;
use vortex::editions::EditionDeclaration;
use vortex::editions::EditionFamily;
use vortex::editions::EditionId;
use vortex::editions::EditionMember;
use vortex::editions::EditionSessionExt;
use vortex::error::VortexResult;
use vortex::layout::LayoutPlugin;
use vortex::layout::LayoutStrategy;
use vortex::layout::layouts::table::TableStrategy;
use vortex::layout::session::LayoutSessionExt;
use vortex::session::VortexSession;

use crate::vortex::bloom::WyrdBloom;
use crate::vortex::bloom::WyrdBloomV1;
use crate::vortex::bloom::writer::WyrdBloomStrategy;
use crate::vortex::variant::WyrdVariant;
use crate::vortex::variant::get::WyrdVariantGet;
use crate::vortex::variant::writer::WyrdVariantStrategy;

/// The `wyrd` edition family: layouts whose wire contract Wyrd owns.
pub static FAMILY: EditionFamily = EditionFamily {
    name: "wyrd",
    origin: "wyrd",
    doc: "Layouts that Wyrd's Bifrost storage writes under Wyrd-owned IDs and wire contracts, \
so a Vortex upgrade cannot change how stored evidence decodes.",
};

/// The November 2026 `wyrd` edition (frozen for backward reads).
pub const WYRD_2026_11_0: EditionId = EditionId::new("wyrd", 2026, 11, 0);

/// The December 2026 `wyrd` edition: adds `vortex.sum_v2` and exact
/// `vortex.sum_i128` granule and file integer sum statistics alongside
/// [`WYRD_2026_11_0`]'s frozen layouts.
pub const WYRD_2026_12_0: EditionId = EditionId::new("wyrd", 2026, 12, 0);

/// The components that [`WYRD_2026_11_0`] adds to the `wyrd` family. Upstream's own `vortex.list`
/// layout and `vortex.uncompressed_size_in_bytes` aggregate join it too, so the writer decomposes
/// lists natively and records exact per-leaf uncompressed sizes in nested file statistics without
/// enabling the preview edition's other components.
pub static DECLARATION: EditionDeclaration = EditionDeclaration {
    edition: Edition {
        id: WYRD_2026_11_0,
        immutable: true,
        min_library_version: None,
    },
    added: &[
        EditionMember::layout(&"wyrd.bloom.v1"),
        EditionMember::layout(&"wyrd.bloom.v2"),
        EditionMember::layout(&"vortex.list"),
        EditionMember::layout(&"wyrd.variant.v1"),
        EditionMember::aggregate(&"vortex.bounded_max_v2"),
        EditionMember::aggregate(&"vortex.bounded_min_v2"),
        EditionMember::aggregate(&"vortex.uncompressed_size_in_bytes"),
    ],
};

/// The components that [`WYRD_2026_12_0`] adds to the `wyrd` family on top of
/// [`WYRD_2026_11_0`].
pub static DECLARATION_2026_12_0: EditionDeclaration = EditionDeclaration {
    edition: Edition {
        id: WYRD_2026_12_0,
        immutable: true,
        min_library_version: None,
    },
    added: &[
        EditionMember::aggregate(&"vortex.sum_v2"),
        EditionMember::aggregate(&"vortex.sum_i128"),
    ],
};

/// Register the Wyrd layouts, the [`WyrdVariantGet`] scalar function and the [`WYRD_2026_11_0`]
/// edition with `session`, and enable the edition for writing alongside whatever `core` edition
/// the session already enables.
///
/// Call it once on a session; the family and edition are declared only where they are not
/// declared yet.
///
/// # Errors
///
/// Returns an error if another `wyrd` edition already holds one of these layouts.
pub fn initialize(session: &VortexSession) -> VortexResult<()> {
    let layouts = session.layouts();
    layouts.register(&WyrdBloom as &dyn LayoutPlugin);
    layouts.register(&WyrdBloomV1 as &dyn LayoutPlugin);
    layouts.register(&WyrdVariant as &dyn LayoutPlugin);
    drop(layouts);
    session.scalar_fns().register(WyrdVariantGet);
    crate::vortex::variant::register_kernels(session);
    if session.editions().find_family(FAMILY.name).is_none() {
        session.editions().declare_family(&FAMILY)?;
    }
    if session.editions().find(&WYRD_2026_11_0).is_none() {
        session.register_edition(&DECLARATION)?;
    }
    if session.editions().find(&WYRD_2026_12_0).is_none() {
        session.register_edition(&DECLARATION_2026_12_0)?;
    }
    session.enable_edition(WYRD_2026_11_0)?;
    session.enable_edition(WYRD_2026_12_0)
}

/// One column that gets per-zone Bloom filters.
#[derive(Clone, Debug)]
pub struct BloomColumn {
    /// The column's path from the table root.
    pub(in crate::vortex) path: FieldPath,
    /// The column's Iceberg field ID, recorded in each filter's header.
    pub(in crate::vortex) field_id: i32,
    /// The false-positive probability each filter is sized for.
    pub(in crate::vortex) fpp: f64,
}

impl BloomColumn {
    /// Bloom filters for the column at `path` with Iceberg `field_id`, sized for false-positive
    /// probability `fpp`.
    ///
    /// # Errors
    ///
    /// Returns an error if `fpp` is not in `(0, 1)` or a full zone's filter would exceed the
    /// maximum filter length.
    pub fn try_new(path: FieldPath, field_id: i32, fpp: f64) -> VortexResult<Self> {
        super::bloom::filter_bytes(super::bloom::MAX_ZONE_ROWS as u64, fpp)?;
        Ok(Self {
            path,
            field_id,
            fpp,
        })
    }
}

/// Route `table`'s Variant streams through the Wyrd layout and wrap each of `blooms` in a
/// `wyrd.bloom.v1` writer around the table's leaf strategy.
///
/// Pass this to the file writer's table customizer. Variant children are written through the
/// same dispatcher, so nested fields get the ordinary field writers; lists take the native
/// `vortex.list` writer that the enabled edition selects.
pub fn wyrd_table_strategy(table: TableStrategy, blooms: &[BloomColumn]) -> TableStrategy {
    let mut table =
        table.with_structural_factory(|dtype, table| -> Option<Arc<dyn LayoutStrategy>> {
            match dtype {
                DType::Variant(_) => {
                    Some(Arc::new(WyrdVariantStrategy::new(Arc::new(table.clone()))))
                }
                _ => None,
            }
        });
    for bloom in blooms {
        let writer = WyrdBloomStrategy::from_column(bloom, Arc::clone(table.leaf()));
        table = table.with_field_writer(bloom.path.clone(), Arc::new(writer));
    }
    table
}
