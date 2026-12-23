//! Card references authored inside specs.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};

use crate::envelope::{CardKind, Spec};
use crate::ids::{CardName, CardUid};
use crate::refs::ReferenceSlotVisitor;
use wyrd_semver::VersionBlock;

/// Reference to a registered Card by kind, name, one version, and optional UID.
///
/// Identity is `(kind, name, version)` within the authenticated tenant; the
/// canonical text form is `Kind/name@version[#uid]`. Unknown fields, such as
/// the removed `space`, are refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardRef {
    /// Referenced Card kind.
    pub kind: CardKind,
    /// Referenced Card name.
    pub name: CardName,
    /// Exact referenced Card version.
    pub version: VersionBlock,
    /// Optional server-resolved durable UID.
    ///
    /// Authors identify a dependency with `(kind, name, version)` and
    /// may omit this field. The server resolves that reference to a [`CardUid`]
    /// before registration; the UID is then used for durable authorization and
    /// lineage without changing the authored reference identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<CardUid>,
}

/// Exact named identity for a [`CardRef`], excluding its server-resolved UID.
///
/// This is an in-memory key for matching authored, graph, and registry
/// references. It is not a wire shape. The version is kept as its canonical
/// string because identity equality is exact rather than semver-ordered.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CardRefIdentity {
    /// Card kind.
    pub kind: CardKind,
    /// Card name.
    pub name: CardName,
    /// Exact version string.
    pub version: String,
}

/// Declaration-only reference to another submission in the same request.
///
/// A sibling names its target by kind and name and may omit the version: the
/// server selects omitted versions during declaration, then replaces every
/// sibling with the target's exact registered [`CardRef`] before the parent is
/// hashed and persisted. An explicit version matches the submission with that
/// exact version; an omitted version matches the sole submission with that
/// kind and name, and several candidates make the link ambiguous. Siblings
/// never appear in durable specs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SiblingRef {
    /// Target submission kind.
    pub kind: CardKind,
    /// Target submission name.
    pub name: CardName,
    /// Target submission version, when the author pinned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionBlock>,
}

impl SiblingRef {
    /// The exact identity key, when this sibling carries a version.
    #[must_use]
    pub fn identity_key(&self) -> Option<CardRefIdentity> {
        self.version.as_ref().map(|version| CardRefIdentity {
            kind: self.kind.clone(),
            name: self.name.clone(),
            version: version.as_str().to_owned(),
        })
    }

    /// The exact UID-free [`CardRef`] this sibling names, when it carries a
    /// version.
    #[must_use]
    pub fn to_card_ref(&self) -> Option<CardRef> {
        Some(CardRef {
            kind: self.kind.clone(),
            name: self.name.clone(),
            version: self.version.clone()?,
            uid: None,
        })
    }

    /// True when `card_ref` is a submission this sibling may name: the same
    /// kind and name, and the same version when this sibling has one.
    #[must_use]
    pub fn matches(&self, card_ref: &CardRef) -> bool {
        self.kind == card_ref.kind
            && self.name == card_ref.name
            && self
                .version
                .as_ref()
                .is_none_or(|version| version == &card_ref.version)
    }
}

impl From<&CardRef> for SiblingRef {
    /// The sibling naming `card_ref`'s exact kind, name, and version, as a
    /// graph rewrites a submitted target; the UID is dropped because a
    /// sibling names a submission, not a registered Card.
    fn from(card_ref: &CardRef) -> Self {
        Self {
            kind: card_ref.kind.clone(),
            name: card_ref.name.clone(),
            version: Some(card_ref.version.clone()),
        }
    }
}

impl fmt::Display for SiblingRef {
    /// Writes `Kind/name`, with `@version` only when the sibling names one,
    /// so diagnostics show an omitted version as omitted.
    ///
    /// # Errors
    ///
    /// Returns the formatter's error when writing fails.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.kind.wire_name(), self.name)?;
        if let Some(version) = &self.version {
            write!(f, "@{version}")?;
        }
        Ok(())
    }
}

/// A reference position that requires durable identity.
///
/// Loaders rewrite `Path` values to `Sibling` values before submitting a request;
/// the server rejects unresolved paths at the wire boundary. Authored `Ref`
/// values remain external references even when they identify a submitted card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", untagged)]
pub enum Ref {
    /// A direct reference to a registered Card.
    Ref(CardRef),
    /// A declaration-only reference to another submission in the same request.
    Sibling {
        /// Identity of the sibling submission; its version may be omitted.
        sibling: SiblingRef,
    },
    /// A local authored path awaiting loader resolution.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    Path(PathBuf),
}

/// Decode the authored forms as `untagged` does, but report an object that is
/// no sibling by the [`CardRef`] error, so a removed or misspelled reference
/// field names its cause instead of "did not match any variant".
impl<'de> Deserialize<'de> for Ref {
    /// Buffer the value: a string is a path, an object with `sibling` is a
    /// sibling, and any other value must be a [`CardRef`].
    ///
    /// # Errors
    /// Returns the [`CardRef`] decode error when no form matches.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The wire shape of [`Ref::Sibling`].
        #[derive(Deserialize)]
        struct Sibling {
            /// Identity of the sibling submission.
            sibling: SiblingRef,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(path) => Ok(Self::Path(path.into())),
            serde_json::Value::Object(ref object) if object.contains_key("sibling") => {
                Sibling::deserialize(value)
                    .map(|Sibling { sibling }| Self::Sibling { sibling })
                    .map_err(D::Error::custom)
            }
            value => CardRef::deserialize(value)
                .map(Self::Ref)
                .map_err(D::Error::custom),
        }
    }
}

impl Ref {
    /// Return the exact [`CardRef`] when this is a durable reference.
    ///
    /// Returns `None` for a declaration-only [`Ref::Sibling`] and for a
    /// [`Ref::Path`] a loader has not yet rewritten; declaration replaces both
    /// with an exact reference before a spec is persisted.
    #[must_use]
    pub fn as_card_ref(&self) -> Option<&CardRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref),
            Self::Sibling { .. } | Self::Path(_) => None,
        }
    }

    /// Mutable variant of [`Ref::as_card_ref`].
    #[must_use]
    pub fn as_card_ref_mut(&mut self) -> Option<&mut CardRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref),
            Self::Sibling { .. } | Self::Path(_) => None,
        }
    }

    /// Return the sibling identity when this is a declaration-only sibling.
    #[must_use]
    pub fn as_sibling(&self) -> Option<&SiblingRef> {
        match self {
            Self::Sibling { sibling } => Some(sibling),
            Self::Ref(_) | Self::Path(_) => None,
        }
    }

    /// The kind, name, and version (when known) of the Card this slot names,
    /// whether it is a durable reference or a sibling.
    ///
    /// Returns `None` for an unresolved path.
    #[must_use]
    pub fn target(&self) -> Option<SiblingRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref.into()),
            Self::Sibling { sibling } => Some(sibling.clone()),
            Self::Path(_) => None,
        }
    }
}

impl From<CardRef> for Ref {
    fn from(card_ref: CardRef) -> Self {
        Self::Ref(card_ref)
    }
}

/// A reference position that may carry an embedded child spec.
///
/// Loaders rewrite `Path` values to `Sibling` values before submitting a request;
/// the server rejects unresolved paths at the wire boundary. `Inline`
/// bodies are authored, not synthesized by the loader.
#[derive(Debug, Clone, PartialEq, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", untagged)]
#[schemars(rename = "InlineableRef_for_{T}")]
pub enum InlineableRef<T> {
    /// A direct reference to a registered Card.
    Ref(CardRef),
    /// A declaration-only reference to another submission in the same request.
    Sibling {
        /// Identity of the sibling submission; its version may be omitted.
        sibling: SiblingRef,
    },
    /// An embedded child spec.
    Inline(Box<T>),
    /// A local authored path awaiting loader resolution.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    Path(PathBuf),
}

/// Decode the authored forms in declaration order, as `untagged` does, but
/// report a value that is no reference, sibling, or path by the embedded
/// spec's own error, so an invalid inline field such as an over-long
/// `group_end.after` names its cause instead of "did not match any variant".
impl<'de, T: DeserializeOwned> Deserialize<'de> for InlineableRef<T> {
    /// Buffer the value, then try a reference, a sibling, and the inline
    /// spec; a string the spec refuses is a path.
    ///
    /// # Errors
    /// Returns the inline spec's decode error when no form matches.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The wire shape of [`InlineableRef::Sibling`].
        #[derive(Deserialize)]
        struct Sibling {
            /// Identity of the sibling submission.
            sibling: SiblingRef,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Ok(card_ref) = CardRef::deserialize(&value) {
            return Ok(Self::Ref(card_ref));
        }
        if let Ok(Sibling { sibling }) = Sibling::deserialize(&value) {
            return Ok(Self::Sibling { sibling });
        }
        match (T::deserialize(&value), value) {
            (Ok(body), _) => Ok(Self::Inline(Box::new(body))),
            (Err(_), serde_json::Value::String(path)) => Ok(Self::Path(path.into())),
            (Err(_), value @ serde_json::Value::Object(_)) if looks_like_card_ref(&value) => {
                CardRef::deserialize(value)
                    .map(Self::Ref)
                    .map_err(D::Error::custom)
            }
            (Err(error), _) => Err(D::Error::custom(error)),
        }
    }
}

/// True when an object carries every [`CardRef`] identity field, so a failed
/// decode is a malformed reference rather than a malformed inline body.
fn looks_like_card_ref(value: &serde_json::Value) -> bool {
    ["kind", "name", "version"]
        .iter()
        .all(|field| value.get(field).is_some())
}

impl<T> InlineableRef<T> {
    /// Return the exact [`CardRef`] when this is a durable reference.
    ///
    /// Returns `None` for a declaration-only [`InlineableRef::Sibling`], an
    /// [`InlineableRef::Path`] the loader has not resolved, and an
    /// [`InlineableRef::Inline`] body, which is embedded, not referenced.
    #[must_use]
    pub fn as_card_ref(&self) -> Option<&CardRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref),
            Self::Sibling { .. } | Self::Inline(_) | Self::Path(_) => None,
        }
    }

    /// Mutable variant of [`InlineableRef::as_card_ref`].
    #[must_use]
    pub fn as_card_ref_mut(&mut self) -> Option<&mut CardRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref),
            Self::Sibling { .. } | Self::Inline(_) | Self::Path(_) => None,
        }
    }

    /// The kind, name, and version (when known) of the Card this slot names,
    /// whether it is a durable reference or a sibling.
    ///
    /// Returns `None` for an inline body or an unresolved path.
    #[must_use]
    pub fn target(&self) -> Option<SiblingRef> {
        match self {
            Self::Ref(card_ref) => Some(card_ref.into()),
            Self::Sibling { sibling } => Some(sibling.clone()),
            Self::Inline(_) | Self::Path(_) => None,
        }
    }

    /// Return the embedded child body when authored inline.
    #[must_use]
    pub fn as_inline(&self) -> Option<&T> {
        match self {
            Self::Inline(body) => Some(body),
            Self::Ref(_) | Self::Sibling { .. } | Self::Path(_) => None,
        }
    }

    /// Return the embedded child body mutably when authored inline.
    #[must_use]
    pub fn as_inline_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::Inline(body) => Some(body),
            Self::Ref(_) | Self::Sibling { .. } | Self::Path(_) => None,
        }
    }

    /// Return the sibling identity when this is a declaration-only sibling.
    #[must_use]
    pub fn as_sibling(&self) -> Option<&SiblingRef> {
        match self {
            Self::Sibling { sibling } => Some(sibling),
            Self::Ref(_) | Self::Inline(_) | Self::Path(_) => None,
        }
    }

    /// Project an identity-bearing slot onto the durable [`Ref`] shape,
    /// keeping its authored provenance: an external `Ref` stays `Ref` and a
    /// loader `Sibling` stays `Sibling`, so consumers never infer the body's
    /// source from identity alone.
    ///
    /// Returns `None` for an inline body or an unresolved path.
    #[must_use]
    pub fn to_durable(&self) -> Option<Ref> {
        match self {
            Self::Ref(card_ref) => Some(Ref::Ref(card_ref.clone())),
            Self::Sibling { sibling } => Some(Ref::Sibling {
                sibling: sibling.clone(),
            }),
            Self::Inline(_) | Self::Path(_) => None,
        }
    }
}

impl<T> From<CardRef> for InlineableRef<T> {
    fn from(card_ref: CardRef) -> Self {
        Self::Ref(card_ref)
    }
}

impl From<skald_spec::Prompt> for InlineableRef<skald_spec::Prompt> {
    fn from(prompt: skald_spec::Prompt) -> Self {
        Self::Inline(Box::new(prompt))
    }
}

impl From<crate::card::agent::AgentSpec> for InlineableRef<crate::card::agent::AgentSpec> {
    fn from(spec: crate::card::agent::AgentSpec) -> Self {
        Self::Inline(Box::new(spec))
    }
}

impl CardRef {
    /// Return the exact named identity key for this reference.
    #[must_use]
    pub fn identity_key(&self) -> CardRefIdentity {
        CardRefIdentity {
            kind: self.kind.clone(),
            name: self.name.clone(),
            version: self.version.as_str().to_owned(),
        }
    }

    /// True when two card refs share the exact named identity tuple.
    ///
    /// The optional `uid` is ignored — authorization is identity-based on
    /// `(kind, name, version)` only.
    #[must_use]
    pub fn same_identity(&self, other: &CardRef) -> bool {
        self.kind == other.kind && self.name == other.name && self.version == other.version
    }
}

/// A principal's card authorization set.
///
/// Authorization is identity-based on `(kind, name, version)`. The
/// optional resolved `uid` is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CardRefScope(Vec<CardRef>);

impl CardRefScope {
    /// Borrow scope members.
    #[must_use]
    pub fn as_slice(&self) -> &[CardRef] {
        &self.0
    }

    /// Whether the scope has no members.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Number of scope members.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Build a scope and guarantee that `root` is the first member.
    ///
    /// Duplicate identity (same `(kind, name, version)`, ignoring `uid`)
    /// is removed. Root is always retained as the first element.
    ///
    /// A duplicate that carries a resolved `uid` donates it to the retained
    /// entry. Mint resolves each scope member against the tenant-local
    /// registry while its callers still hold the authored, UID-less root, so
    /// without this the resolved root identity would be dropped and ingest
    /// could not stamp `subject_card_uid` from signed claims alone.
    #[must_use]
    pub fn from_root_and_members(
        root: &CardRef,
        members: impl IntoIterator<Item = CardRef>,
    ) -> Self {
        let mut scope = vec![root.clone()];
        for member in members {
            match scope
                .iter_mut()
                .find(|existing| existing.same_identity(&member))
            {
                Some(existing) => {
                    if existing.uid.is_none() {
                        existing.uid = member.uid;
                    }
                }
                None => scope.push(member),
            }
        }
        Self(scope)
    }

    /// Build an own-card-only scope.
    ///
    /// Passing this as `card_ref_scope` on issuance is the canonical way to
    /// express "this token is scoped only to its own card." An empty
    /// `card_ref_scope` on a received wire token carries the same meaning and
    /// is upgraded to `own` by the verifier's `seed_scope` call.
    #[must_use]
    pub fn own(root: &CardRef) -> Self {
        Self::from_root_and_members(root, std::iter::empty())
    }

    /// True when the scope is empty (vacuously) or contains the root card.
    ///
    /// An empty scope is permitted because the wire format omits the scope
    /// field for own-scoped tokens and the verifier upgrades it to `own(root)`
    /// via `seed_scope`. If you need a stricter guarantee that the root was
    /// explicitly present at construction time, use `authorizes` on a
    /// non-empty scope.
    #[must_use]
    pub fn permits_root(&self, root: &CardRef) -> bool {
        self.is_empty() || self.authorizes(root)
    }

    /// Return true when `card` is authorized by identity.
    #[must_use]
    pub fn authorizes(&self, card: &CardRef) -> bool {
        self.0.iter().any(|member| member.same_identity(card))
    }

    /// The resolved UIDs of this scope's members, in member order.
    ///
    /// This is the set a row's `subject_card_uid` correlation is authorized against:
    /// the UIDs the mint signed onto the scope. A member without a resolved
    /// UID contributes none, so no row can correlate to it.
    #[must_use]
    pub fn uids(&self) -> Vec<CardUid> {
        self.0
            .iter()
            .filter_map(|member| member.uid.clone())
            .collect()
    }
}

/// Serializes as a JSON array of `Display` strings (`"Kind/name@version"`).
///
/// This is the canonical wire encoding for `card_ref_scope` members in JWT claims
/// and HTTP payloads. Individual `card_ref` fields use an object shape instead —
/// this asymmetry exists because scope members are positional (root-first) and
/// compact by design. An empty array means "own-card scope"; the verifier upgrades
/// it to `own(root)` via `seed_scope`.
impl Serialize for CardRefScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(ToString::to_string))
    }
}

impl<'de> Deserialize<'de> for CardRefScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let members: Vec<CardRef> = Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(|s| s.parse::<CardRef>().map_err(serde::de::Error::custom))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(match members.as_slice() {
            [] => Self::default(),
            [root, rest @ ..] => Self::from_root_and_members(root, rest.iter().cloned()),
        })
    }
}

/// Every card ref a spec declares, for auth-scope traversal.
#[must_use]
pub fn scope_child_card_refs(spec: &Spec) -> Vec<CardRef> {
    let mut spec = spec.clone();
    let mut references = Vec::new();
    ReferenceSlotVisitor::visit(&mut spec, |slot| {
        references.extend(slot.value.as_card_ref().cloned());
    });
    references
}

/// Return every unresolved local Card reference path in a spec.
///
/// Traversal follows the typed reference visitor, including nested inline
/// Prompt and Agent bodies, and preserves declaration order.
#[must_use]
pub fn unresolved_card_ref_paths(spec: &Spec) -> Vec<PathBuf> {
    let mut spec = spec.clone();
    let mut paths = Vec::new();
    ReferenceSlotVisitor::visit(&mut spec, |slot| {
        paths.extend(slot.value.as_path().map(std::path::Path::to_path_buf));
    });
    paths
}

/// Return every registration-only sibling reference in declaration order.
///
/// Siblings express request-time registration intent rather than durable Card
/// identity. The typed visitor includes nested inline Agent and Prompt bodies,
/// so this helper lets persistence and read projections reject that intent
/// without traversing serialized JSON.
#[must_use]
pub fn registration_only_sibling_refs(spec: &Spec) -> Vec<SiblingRef> {
    let mut spec = spec.clone();
    let mut siblings = Vec::new();
    ReferenceSlotVisitor::visit(&mut spec, |slot| {
        siblings.extend(slot.value.as_sibling().cloned());
    });
    siblings
}

/// Bind server-resolved UIDs to the card references discovered by
/// [`scope_child_card_refs`]. The input pairs are authoritative; JSON values
/// are used only as the serialization boundary for the already typed spec and
/// are matched against the complete serialized `CardRef` identity shape. Any
/// existing `uid` is ignored because the server must replace authored values
/// with the UID it resolved.
///
/// # Panics
///
/// Panics if `CardRef` serialization fails, which it cannot.
pub fn bind_scoped_card_ref_uids(
    kind: &CardKind,
    spec: Spec,
    resolved: &[(CardRef, CardUid)],
) -> Result<Spec, crate::envelope::SpecDecodeError> {
    if resolved.is_empty() {
        return Ok(spec);
    }
    let mut value =
        serde_json::to_value(spec).map_err(|error| crate::envelope::SpecDecodeError {
            kind: kind.wire_name().to_owned(),
            message: error.to_string(),
        })?;
    for (card_ref, uid) in resolved {
        let mut target =
            serde_json::to_value(card_ref).expect("CardRef serialization is infallible");
        if let serde_json::Value::Object(object) = &mut target {
            object.remove("uid");
        }
        let uid_value = serde_json::to_value(uid).expect("CardUid serialization is infallible");
        bind_serialized_ref(&mut value, &target, &uid_value);
    }
    Spec::from_kind_and_value(kind, value)
}

/// Walk a serialized spec and add one resolved UID to exact `CardRef` objects.
///
/// Matching the complete serialized reference identity prevents a short generic
/// object with the same four identity fields from being rewritten accidentally.
/// The optional UID is excluded from the comparison so stale authored UIDs are
/// replaced. The traversal visits nested arrays and objects because references
/// can appear in several kind-specific spec shapes.
fn bind_serialized_ref(
    value: &mut serde_json::Value,
    target: &serde_json::Value,
    uid: &serde_json::Value,
) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                bind_serialized_ref(value, target, uid);
            }
        }
        serde_json::Value::Object(object) => {
            let mut identity = object.clone();
            identity.remove("uid");
            if serde_json::Value::Object(identity) == *target {
                object.insert("uid".to_owned(), uid.clone());
            }
            for value in object.values_mut() {
                bind_serialized_ref(value, target, uid);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

impl fmt::Display for CardRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}@{}",
            self.kind.wire_name(),
            self.name,
            self.version
        )?;
        if let Some(uid) = &self.uid {
            write!(f, "#{uid}")?;
        }
        Ok(())
    }
}

impl FromStr for CardRef {
    type Err = CardRefParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (head, uid) = match value.split_once('#') {
            Some((head, uid)) => (head, Some(uid.parse().map_err(CardRefParseError::Uid)?)),
            None => (value, None),
        };
        let (before_version, version) = head
            .rsplit_once('@')
            .ok_or(CardRefParseError::MissingVersion)?;
        if before_version.matches('/').count() > 1 {
            return Err(CardRefParseError::TooManySegments);
        }
        let mut parts = before_version.split('/');
        let kind = parts
            .next()
            .ok_or(CardRefParseError::MissingKind)
            .and_then(parse_card_kind)?;
        let name = parts
            .next()
            .ok_or(CardRefParseError::MissingName)?
            .parse()
            .map_err(CardRefParseError::Name)?;

        Ok(Self {
            kind,
            name,
            version: version.parse().map_err(CardRefParseError::Version)?,
            uid,
        })
    }
}

fn parse_card_kind(value: &str) -> Result<CardKind, CardRefParseError> {
    CardKind::native()
        .into_iter()
        .find(|kind| kind.wire_name() == value)
        .ok_or_else(|| CardRefParseError::Kind(value.to_owned()))
}

/// Card reference text parse error.
#[derive(Debug, thiserror::Error)]
pub enum CardRefParseError {
    /// Missing kind segment.
    #[error("card ref is missing kind")]
    MissingKind,
    /// Missing name segment.
    #[error("card ref is missing name")]
    MissingName,
    /// Missing version suffix.
    #[error("card ref is missing @version")]
    MissingVersion,
    /// Too many slash-delimited segments.
    #[error("card ref must be Kind/name@version[#uid]")]
    TooManySegments,
    /// Unknown card kind.
    #[error("unknown card kind: {0}")]
    Kind(String),
    /// Name failed validation.
    #[error("invalid name: {0}")]
    Name(crate::ids::IdError),
    /// Version failed validation.
    #[error("invalid version: {0}")]
    Version(wyrd_semver::VersionError),
    /// UID failed validation.
    #[error("invalid uid: {0}")]
    Uid(crate::ids::IdError),
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::card::agent::{AgentRunConfigSpec, AgentSpec};
    use crate::card::audit::AuditSpec;
    use crate::card::service::{ServiceComponent, ServiceSpec};

    fn sample_ref() -> CardRef {
        CardRef {
            kind: CardKind::Artifact,
            name: CardName::new("weights").expect("static name is valid"),
            version: VersionBlock::parse("1.0.0").expect("static version is valid"),
            uid: None,
        }
    }

    #[test]
    fn card_ref_display_and_from_str_roundtrip() {
        let card_ref = CardRef {
            kind: CardKind::Service,
            name: CardName::new("billing").expect("static name is valid"),
            version: VersionBlock::parse("1.0.0").expect("static version is valid"),
            uid: None,
        };

        let text = card_ref.to_string();
        let parsed: CardRef = text.parse().expect("card ref parses");

        assert_eq!(text, "Service/billing@1.0.0");
        assert_eq!(parsed, card_ref);
    }

    #[test]
    fn card_ref_canonical_round_trip() {
        let card_ref = sample_ref();

        let parsed: CardRef = card_ref.to_string().parse().expect("card ref parses");

        assert_eq!(parsed, card_ref);
    }

    #[test]
    fn card_ref_with_uid_round_trip() {
        let card_ref = CardRef {
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid"),
            ),
            ..sample_ref()
        };

        let text = card_ref.to_string();
        let parsed: CardRef = text.parse().expect("card ref parses");

        assert_eq!(
            text,
            "Artifact/weights@1.0.0#01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11"
        );
        assert_eq!(parsed, card_ref);
    }

    #[test]
    fn card_ref_display_fromstr_inverse() {
        let card_ref = sample_ref();

        let parsed: CardRef = card_ref.to_string().parse().expect("card ref parses");

        assert_eq!(parsed.to_string(), card_ref.to_string());
    }

    #[test]
    fn card_ref_canonical_bytes_pinned() {
        let card_ref = CardRef {
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid"),
            ),
            ..sample_ref()
        };

        let bytes = serde_json::to_vec(&card_ref).expect("card ref serializes");

        assert_eq!(
            std::str::from_utf8(&bytes).expect("json is utf8"),
            r#"{"kind":"Artifact","name":"weights","version":"1.0.0","uid":"01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11"}"#
        );
    }

    #[test]
    fn card_ref_serde_roundtrips() {
        let card_ref = sample_ref();
        let json = serde_json::to_string(&card_ref).expect("serialize");
        let parsed: CardRef = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(card_ref, parsed);
    }

    /// A sibling serializes under its explicit `sibling` wrapper and parses
    /// back to the same reference.
    ///
    /// # Panics
    ///
    /// Panics when the sibling does not round-trip through that wire shape.
    #[test]
    fn sibling_ref_uses_explicit_wire_wrapper() {
        let reference = Ref::Sibling {
            sibling: SiblingRef::from(&sample_ref()),
        };
        let json = serde_json::to_value(&reference).expect("sibling ref serializes");
        assert_eq!(json, serde_json::json!({"sibling": sample_ref()}));
        let parsed: Ref = serde_json::from_value(json).expect("sibling ref deserializes");
        assert_eq!(parsed, reference);
    }

    #[test]
    fn card_ref_skips_none_uid() {
        let card_ref = CardRef {
            kind: CardKind::Model,
            name: CardName::new("churn").expect("static name is valid"),
            version: VersionBlock::parse("1.0.0").expect("static version is valid"),
            uid: None,
        };
        let json = serde_json::to_string(&card_ref).expect("serialize");
        assert_eq!(json, r#"{"kind":"Model","name":"churn","version":"1.0.0"}"#);
    }

    /// The compact claim encoding is the only Card-scope contract on the wire,
    /// so it must carry each member's resolved registry UID through mint,
    /// signing, and verification without a parallel identity-to-UID map.
    #[test]
    fn card_ref_scope_serde_preserves_resolved_uids() {
        let root = CardRef {
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid"),
            ),
            ..sample_ref()
        };
        let secondary = CardRef {
            kind: CardKind::Model,
            name: CardName::new("scorer").expect("static name is valid"),
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b22").expect("static uid is valid"),
            ),
            ..sample_ref()
        };
        let scope = CardRefScope::from_root_and_members(&root, [secondary.clone()]);

        let json = serde_json::to_string(&scope).expect("scope serializes");
        let parsed: CardRefScope = serde_json::from_str(&json).expect("scope deserializes");

        assert_eq!(
            json,
            r#"["Artifact/weights@1.0.0#01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11","Model/scorer@1.0.0#01890f28-7c4a-7cc3-98e7-4f4a3c2d1b22"]"#,
            "compact claim encoding carries every resolved uid"
        );
        assert_eq!(parsed, scope, "round trip preserves the whole scope");
        assert_eq!(
            parsed.as_slice()[0].uid,
            root.uid,
            "root uid survives the claim round trip"
        );
        assert_eq!(
            parsed.as_slice()[1].uid,
            secondary.uid,
            "secondary uid survives the claim round trip"
        );
    }

    /// Mint holds the authored, UID-less root while the registry walk resolves
    /// the same identity, so the resolved UID must survive deduplication.
    #[test]
    fn from_root_and_members_adopts_resolved_root_uid() {
        let authored = sample_ref();
        let resolved = CardRef {
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid"),
            ),
            ..sample_ref()
        };

        let scope = CardRefScope::from_root_and_members(&authored, [resolved.clone()]);

        assert_eq!(
            scope.len(),
            1,
            "the resolved duplicate is still deduplicated"
        );
        assert_eq!(
            scope.as_slice()[0].uid,
            resolved.uid,
            "the resolved uid is adopted onto the retained root"
        );
    }

    #[test]
    fn binding_replaces_an_authored_uid_with_the_server_uid() {
        let authored_uid =
            CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid");
        let resolved_uid =
            CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b12").expect("static uid is valid");
        let authored_ref = CardRef {
            kind: CardKind::Prompt,
            name: CardName::new("system-prompt").expect("static name is valid"),
            version: VersionBlock::parse("1.0.0").expect("static version is valid"),
            uid: Some(authored_uid),
        };
        let lookup_ref = CardRef {
            uid: None,
            ..authored_ref.clone()
        };
        let spec = Spec::Audit(AuditSpec {
            subject_refs: vec![authored_ref.into()],
            ..AuditSpec::default()
        });

        let bound = bind_scoped_card_ref_uids(
            &CardKind::Audit,
            spec,
            &[(lookup_ref, resolved_uid.clone())],
        )
        .expect("Audit spec remains valid after UID binding");

        let Spec::Audit(bound) = bound else {
            panic!("expected an Audit spec");
        };
        assert_eq!(
            bound.subject_refs[0]
                .as_card_ref()
                .and_then(|card_ref| card_ref.uid.clone()),
            Some(resolved_uid)
        );
    }

    /// Flat identity is `Kind/name@version[#uid]`: kind, name, and version
    /// separate identities, the UID does not, and every removed space form is
    /// refused with a message naming the expected shape.
    ///
    /// # Panics
    /// Panics when a flat reference fails to parse or round-trip, identities
    /// compare wrongly, or a removed space form is accepted or refused without
    /// naming the expected shape.
    #[test]
    fn flat_card_reference_contract() {
        let card_ref: CardRef = "Service/checkout@1.0.0".parse().expect("flat ref parses");
        assert_eq!(card_ref.kind, CardKind::Service);
        assert_eq!(card_ref.name.as_str(), "checkout");
        assert_eq!(card_ref.version.as_str(), "1.0.0");
        assert_eq!(card_ref.to_string(), "Service/checkout@1.0.0");

        let other_kind = CardRef {
            kind: CardKind::Agent,
            ..card_ref.clone()
        };
        assert!(!card_ref.same_identity(&other_kind), "kind is identity");

        let error = "prod/Service/checkout@1.0.0"
            .parse::<CardRef>()
            .expect_err("space-bearing text is refused");
        assert!(
            error.to_string().contains("Kind/name@version"),
            "refusal names the flat shape: {error}"
        );

        let error = serde_json::from_str::<CardRef>(
            r#"{"kind":"Service","name":"checkout","version":"1.0.0","space":"prod"}"#,
        )
        .expect_err("space field is refused");
        assert!(
            error.to_string().contains("unknown field `space`"),
            "{error}"
        );

        let error = serde_json::from_str::<Ref>(
            r#"{"kind":"Service","name":"checkout","version":"1.0.0","space":"prod"}"#,
        )
        .expect_err("space field is refused in a reference slot");
        assert!(
            error.to_string().contains("unknown field `space`"),
            "{error}"
        );

        let error = serde_json::from_str::<InlineableRef<skald_spec::Prompt>>(
            r#"{"kind":"Prompt","name":"answer","version":"1.0.0","space":"prod"}"#,
        )
        .expect_err("space field is refused in an inlineable slot");
        assert!(
            error.to_string().contains("unknown field `space`"),
            "{error}"
        );
    }

    #[test]
    fn card_ref_identity_ignores_uid_but_includes_version() {
        let first = sample_ref();
        let with_uid = CardRef {
            uid: Some(
                CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11").expect("static uid is valid"),
            ),
            ..first.clone()
        };
        assert!(first.same_identity(&with_uid));

        let different_version = CardRef {
            version: VersionBlock::parse("2.0.0").expect("static version is valid"),
            ..first
        };
        assert!(!with_uid.same_identity(&different_version));
    }

    /// Build a verification binding whose Verifier, Trigger, and Operator
    /// slots are all unresolved authored paths under `dir`.
    fn path_binding(dir: &str) -> crate::card::verifier::VerificationBinding {
        crate::card::verifier::VerificationBinding {
            verifier: Ref::Path(PathBuf::from(format!("{dir}/verifier.yaml"))),
            runs_on: Some(InlineableRef::Path(PathBuf::from(format!(
                "{dir}/trigger.yaml"
            )))),
            on_failure: vec![InlineableRef::Path(PathBuf::from(format!(
                "{dir}/operator.yaml"
            )))],
            on_verdict_change: Vec::new(),
        }
    }

    /// Confirm unresolved Service paths include component-local and
    /// Service-level verification binding slots in visit order.
    #[test]
    fn unresolved_card_ref_paths_include_top_level_slots() {
        let mut spec = ServiceSpec::default();
        spec.components.push(ServiceComponent {
            alias: "model".to_owned(),
            card_ref: Ref::Path(PathBuf::from("components/model.yaml")),
            verified_by: vec![path_binding("component")],
            source: None,
            config: BTreeMap::new(),
            credential_refs: Vec::new(),
        });
        spec.verified_by.push(path_binding("service"));

        assert_eq!(
            unresolved_card_ref_paths(&Spec::Service(spec)),
            vec![
                PathBuf::from("components/model.yaml"),
                PathBuf::from("component/verifier.yaml"),
                PathBuf::from("component/trigger.yaml"),
                PathBuf::from("component/operator.yaml"),
                PathBuf::from("service/verifier.yaml"),
                PathBuf::from("service/trigger.yaml"),
                PathBuf::from("service/operator.yaml"),
            ]
        );
    }

    /// A path reference nested in an inline Agent of an Agent check is
    /// reported as unresolved.
    ///
    /// # Panics
    /// Panics when another set of paths is reported.
    #[test]
    fn unresolved_card_ref_paths_include_nested_slots() {
        let spec = nested_judge(InlineableRef::Path(PathBuf::from("nested/agent.yaml")));

        assert_eq!(
            unresolved_card_ref_paths(&spec),
            vec![PathBuf::from("nested/agent.yaml")]
        );
    }

    #[test]
    fn unresolved_card_ref_paths_are_empty_for_a_resolved_spec() {
        assert!(unresolved_card_ref_paths(&Spec::Service(ServiceSpec::default())).is_empty());
    }

    /// Build a prompt fixture that can be embedded in an inline Agent.
    fn nested_prompt() -> skald_spec::Prompt {
        skald_spec::Prompt::new(
            skald_spec::ProviderRequest::OpenAiChatCompletion(skald_spec::OpenAiChatRequest {
                model: "gpt-test".to_owned(),
                messages: vec![skald_spec::OpenAiChatMessage {
                    role: "user".to_owned(),
                    content: Some(skald_spec::wire::openai_chat::OpenAiMessageContent::Text(
                        "hello".to_owned(),
                    )),
                    ..Default::default()
                }],
                response_format: None,
                stream: None,
                stream_options: None,
                tools: None,
                tool_choice: None,
                parallel_tool_calls: None,
                settings: skald_spec::OpenAiChatSettings::default(),
            }),
            "gpt-test",
        )
        .expect("fixture prompt is valid")
    }

    /// Build an inline Agent whose prompt reference is supplied by the test.
    fn nested_agent(prompt: InlineableRef<skald_spec::Prompt>) -> AgentSpec {
        AgentSpec {
            prompt,
            execution_route: crate::card::agent::ExecutionRoute::Native {},
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        }
    }

    /// Return a Verifier spec whose one requirement is an Agent check of
    /// `agent`.
    ///
    /// # Panics
    /// Panics when the fixed requirement id stops validating.
    fn nested_judge(agent: InlineableRef<AgentSpec>) -> Spec {
        use crate::card::verifier::{AgentCall, Check, Decide, Requirement, VerifierSpec};
        use crate::verification::TaskId;

        Spec::Verifier(VerifierSpec {
            description: None,
            limits: None,
            queue_only: false,
            inputs: BTreeMap::new(),
            steps: Vec::new(),
            requirements: vec![Requirement {
                id: TaskId::new("judge").expect("fixture requirement id is valid"),
                statement: "The answer is grounded.".to_owned(),
                requirement: None,
                check: Check::Agent(
                    AgentCall {
                        agent,
                        inputs: BTreeMap::new(),
                        workspace: BTreeMap::new(),
                    }
                    .into(),
                ),
            }],
            requirement_bindings: None,
            decide: Decide::All,
            context_capture: None,
            order_by: None,
        })
    }

    /// Confirm sibling collection covers top-level and nested slots in visitor order.
    ///
    /// # Panics
    /// Panics when a static name is invalid or another set of siblings is
    /// collected.
    #[test]
    fn registration_only_sibling_refs_include_top_level_and_nested_slots() {
        let top_level = sample_ref();
        let nested = CardRef {
            name: CardName::new("nested-prompt").expect("static name is valid"),
            ..sample_ref()
        };
        let mut service = ServiceSpec::default();
        service.components.push(ServiceComponent {
            alias: "top-level".to_owned(),
            card_ref: Ref::Sibling {
                sibling: SiblingRef::from(&top_level),
            },
            verified_by: Vec::new(),
            source: None,
            config: BTreeMap::new(),
            credential_refs: Vec::new(),
        });
        let spec = nested_judge(InlineableRef::Inline(Box::new(nested_agent(
            InlineableRef::Sibling {
                sibling: SiblingRef::from(&nested),
            },
        ))));

        assert_eq!(
            registration_only_sibling_refs(&Spec::Service(service)),
            vec![SiblingRef::from(&top_level)]
        );
        assert_eq!(
            registration_only_sibling_refs(&spec),
            vec![SiblingRef::from(&nested)]
        );
    }

    /// Confirm durable refs, paths, and inline bodies are not classified as siblings.
    ///
    /// # Panics
    /// Panics when a non-sibling reference is collected.
    #[test]
    fn registration_only_sibling_refs_ignore_other_reference_forms() {
        let durable = sample_ref();
        let path = PathBuf::from("nested/prompt.yaml");
        let mut service = ServiceSpec::default();
        service.components.extend([
            ServiceComponent {
                alias: "durable".to_owned(),
                card_ref: Ref::Ref(durable),
                verified_by: Vec::new(),
                source: None,
                config: BTreeMap::new(),
                credential_refs: Vec::new(),
            },
            ServiceComponent {
                alias: "path".to_owned(),
                card_ref: Ref::Path(path),
                verified_by: Vec::new(),
                source: None,
                config: BTreeMap::new(),
                credential_refs: Vec::new(),
            },
        ]);
        let judge = nested_judge(InlineableRef::Inline(Box::new(nested_agent(
            InlineableRef::Inline(Box::new(nested_prompt())),
        ))));

        assert!(registration_only_sibling_refs(&Spec::Service(service)).is_empty());
        assert!(registration_only_sibling_refs(&judge).is_empty());
    }

    /// Every authored form of an inline position decodes to its variant, and
    /// an object that is neither a reference nor a sibling is reported by the
    /// embedded spec's own error, so an invalid inline field names its cause.
    ///
    /// # Panics
    /// Panics when a form decodes to another variant or the inline refusal
    /// loses the embedded spec's message.
    #[test]
    fn inlineable_ref_reports_the_inline_spec_error() {
        use crate::card::trigger::TriggerSpec;
        let decode =
            |value: serde_json::Value| serde_json::from_value::<InlineableRef<TriggerSpec>>(value);
        let card_ref = serde_json::to_value(sample_ref()).expect("ref encodes");

        assert_eq!(
            decode(card_ref.clone()).expect("ref decodes").as_card_ref(),
            Some(&sample_ref())
        );
        assert_eq!(
            decode(serde_json::json!({ "sibling": card_ref }))
                .expect("sibling decodes")
                .as_sibling(),
            Some(&SiblingRef::from(&sample_ref()))
        );
        assert!(
            decode(serde_json::json!({ "kind": "group_end", "after": "365d" }))
                .expect("inline decodes")
                .as_inline()
                .is_some()
        );
        assert!(matches!(
            decode(serde_json::json!("./trigger.yaml")).expect("path decodes"),
            InlineableRef::Path(_)
        ));
        let refused = decode(serde_json::json!({ "kind": "group_end", "after": "366d" }))
            .expect_err("over a year is refused")
            .to_string();
        assert!(refused.contains("365d"), "{refused}");
    }
}
