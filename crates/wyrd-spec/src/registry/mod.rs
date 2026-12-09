//! Card declaration wire contracts.

/// Offline Card bundle wire projections.
mod bundle;
mod enums;
mod ids;
mod inspection;
mod lookup;
mod reads;
mod submission;
mod upload;

pub use crate::reference::{InlineableRef, Ref};
pub use bundle::{BundleArtifactManifest, BundleCardManifest, BundleManifest, BundleMode};
pub use enums::{CardLifecycleStatus, DeclarationOutcomeKind};
pub use ids::{DeclarationOperationId, PathValidationError, RelativeArtifactPath};
pub use inspection::{
    ArtifactFile, ArtifactFileRef, ArtifactSelection, ArtifactSource, CardFilePreview,
    CardFilePreviewRequest, Crop, DEFAULT_PAGE, DownloadArtifactRequest, DownloadedArtifact,
    ExternalFile, ImageSelection, ListArtifactFilesRequest, ListArtifactFilesResponse, MAX_PAGE,
    OpenArtifactRequest, OpenArtifactResult, OpenedContent, OpenedImage, OpenedTable, OpenedText,
    PreviewMedia, ReadKind, TableRow, TableSelection, TextSelection, TextUnit,
};
pub use lookup::{
    CardLookupItem, CardLookupRequest, CardLookupResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, MAX_CARD_LOOKUP, MAX_LOOKUP_INBOUND, RELATED_PAGE,
    RelatedCardsRequest, RelatedCardsResponse, RelatedDirection, RepositoryEntry,
    RepositoryReadiness, RepositoryShow,
};
pub use reads::{
    ArtifactInventoryResponse, CardInventoryResponse, CardKindCount, CardListOrder, CardLocator,
    CardSummary, DeleteCardResponse, GetCardResponse, ListCardsRequest, ListCardsResponse,
    ListVersionsResponse, StoredArtifactEntry,
};
pub use submission::{
    ArtifactManifestEntry, CardDeclarationOutcome, CardSubmission, CardUploadPlan,
    DeclarationReceipt, DeclarationReplaySeed, DeclareCardRequest, DeclareCardResponse,
    RepositoryHint, canonical_artifact_manifest_hash, validate_artifact_manifest,
};
pub use upload::CardUploadEntry;
