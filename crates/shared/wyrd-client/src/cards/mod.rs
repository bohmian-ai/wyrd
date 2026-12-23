//! Client-side Card registry operations.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

mod download;
mod download_progress;
mod engine;
mod error;
mod handle;
mod progress;
mod pull;
mod reads;
mod saga;

pub use engine::RegistryContext;
pub use handle::{CardSelector, Cards, Declarable};
pub use progress::{DeclarationPhase, DeclarationProgressEvent, DeclarationProgressSink};
pub use pull::{
    BundleArtifactManifest, BundleCardManifest, BundleManifest, BundleMode, CardGraphPuller,
    PullSummary, pulled_input as load_pulled_bundle,
};
pub use wyrd_spec::card::artifact::ArtifactSpec;
pub use wyrd_spec::card::requirement::{
    RequirementManifest, RequirementSelection, ResolvedRequirement,
};
pub use wyrd_spec::envelope::{CardKind, Metadata};
pub use wyrd_spec::protected::{
    ProtectedExecutionReceipt, ProtectedExecutionRequest, ProtectedExecutionResult,
    ProtectedRequirementResult, ProtectedVerifierSelection,
};
pub use wyrd_spec::reference::CardRef;
pub use wyrd_spec::registry::{
    ArtifactInventoryResponse, CardInventoryResponse, CardKindCount, CardLookupItem,
    CardLookupRequest, CardLookupResponse, CardSummary, DeclarationReceipt, ListCardsRequest,
    ListCardsResponse, ListRepositoriesRequest, ListRepositoriesResponse, RelatedCardsRequest,
    RelatedCardsResponse, RelatedDirection, RepositoryEntry, RepositoryReadiness, RepositoryShow,
    StoredArtifactEntry,
};
pub use wyrd_spec::verification::execution::{
    RequirementHistoryEntry, RequirementHistoryPage, RequirementHistoryPosition,
    RequirementHistoryRequest,
};

/// Public surface shape of the `cards` module.
#[cfg(test)]
mod tests {
    use super::{CardSelector, Cards, ListCardsRequest};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    /// The public handle, selector, and request types compose without staged-card or transport exports.
    #[test]
    fn public_surface_compiles_without_staged_card_or_transport_exports() {
        let _ = Cards::connect;
        let _ = Cards::connect_with;
        let _ = CardSelector::named(
            CardKind::Prompt,
            CardName::new("prompt").expect("test name is valid"),
        );
        let _ = ListCardsRequest {
            kind: None,
            name: None,
            version_range: None,
            status: None,
            filter: None,
            include_prerelease: false,
            limit: None,
            cursor: None,
            order: None,
        };
    }
}
