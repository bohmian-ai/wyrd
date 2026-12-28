//! Runtime RBAC permission model.
//!
//! The vocabulary and permission values are pure contracts owned by
//! `wyrd_spec::auth`; runtime re-exports them beside the checker and the
//! request-time effective-permission view.

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use wyrd_spec::auth::{
    Action, BifrostPermissionScope, BifrostSchemaScope, BifrostTableScope, CardPermissionScope,
    GatewayAccess, Permission, PermissionParseError, PermissionScope, PermissionScopeError,
    PermissionSet, Resource, UnrepresentableIntersection,
};
use wyrd_spec::ids::DestinationId;

/// The authority one request holds: the account's current grants, bounded by
/// every mandatory restriction layer.
///
/// `grants` is the server's cached view of the account's direct, group, and
/// provider bindings, shared by reference rather than copied per request.
/// Each ceiling — a signed token ceiling, a credential's current ceiling, a
/// delegation participant's current grants, an accepted execution's frozen
/// authority — is additive internally, and every layer must allow. A layer
/// can only remove authority; none can add what `grants` lacks.
///
/// `revision` is the tenant authorization revision the layers were read at,
/// absent when they came from no tenant snapshot, as a server-minted identity's
/// do. It records provenance and decides nothing here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectivePermissions {
    /// The account's current grants.
    grants: Arc<PermissionSet>,
    /// Restriction layers, in the order attached.
    ceilings: Vec<Arc<PermissionSet>>,
    /// The tenant authorization revision they were read at.
    revision: Option<i64>,
}

impl EffectivePermissions {
    /// Authority of exactly `grants`, with no further restriction.
    #[must_use]
    pub fn new(grants: Arc<PermissionSet>) -> Self {
        Self {
            grants,
            ceilings: Vec::new(),
            revision: None,
        }
    }

    /// The same authority, read at the tenant authorization `revision`.
    #[must_use]
    pub fn at_revision(mut self, revision: i64) -> Self {
        self.revision = Some(revision);
        self
    }

    /// The tenant authorization revision this authority was read at, when it
    /// came from a tenant snapshot.
    #[must_use]
    pub const fn revision(&self) -> Option<i64> {
        self.revision
    }

    /// The same authority bounded additionally by `ceiling`.
    #[must_use]
    pub fn restricted_by(mut self, ceiling: Arc<PermissionSet>) -> Self {
        self.ceilings.push(ceiling);
        self
    }

    /// The account's current grants, before any restriction.
    #[must_use]
    pub fn grants(&self) -> &PermissionSet {
        &self.grants
    }

    /// Every restriction layer, in the order it was attached.
    #[must_use]
    pub fn ceilings(&self) -> &[Arc<PermissionSet>] {
        &self.ceilings
    }

    /// True when the grants and every ceiling cover `required`.
    #[must_use]
    pub fn contains(&self, required: &Permission) -> bool {
        self.grants.contains(required) && self.ceilings.iter().all(|set| set.contains(required))
    }

    /// True when a grant naming specific objects covers `required` and every
    /// ceiling allows it. See [`PermissionSet::contains_object_scoped`].
    #[must_use]
    pub fn contains_object_scoped(&self, required: &Permission) -> bool {
        self.grants.contains_object_scoped(required)
            && self
                .ceilings
                .iter()
                .all(|ceiling| ceiling.contains(required))
    }

    /// True when every layer admits the operation on some object; coarse
    /// admission only, never an object decision. See
    /// [`PermissionSet::covers_operation`].
    #[must_use]
    pub fn covers_operation(&self, resource: &Resource, action: &Action) -> bool {
        self.grants.covers_operation(resource, action)
            && self
                .ceilings
                .iter()
                .all(|set| set.covers_operation(resource, action))
    }

    /// True when every layer admits the Bifrost read surface: a
    /// `bifrost_query:read` grant at some scope, or `executions:read` at some
    /// Card, which reaches the managed verification tables filtered to that
    /// Card's rows. Coarse admission only; each table is still authorized.
    #[must_use]
    pub fn reads_bifrost(&self) -> bool {
        self.covers_operation(&Resource::BifrostQuery, &Action::Read)
            || self.covers_operation(&Resource::Executions, &Action::Read)
    }

    /// True when no layer combination could allow anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty() || self.ceilings.iter().any(|set| set.is_empty())
    }

    /// The single permission set this authority equals, for freezing it as a
    /// durable ceiling or signing it into a restricted token.
    ///
    /// # Errors
    ///
    /// Returns [`UnrepresentableIntersection`] when two layers share
    /// authority that no single set can express, so the caller refuses
    /// instead of widening.
    pub fn flatten(&self) -> Result<PermissionSet, UnrepresentableIntersection> {
        let mut flat = PermissionSet::clone(&self.grants);
        for ceiling in &self.ceilings {
            flat = flat.intersection(ceiling)?;
        }
        Ok(flat)
    }

    /// The Card objects `action` on `resource` reaches: `None` when it
    /// reaches every Card, otherwise exactly the granted families and exact
    /// versions, empty when none.
    ///
    /// Reads, lists and counts filter by this before building results, so
    /// a family grant shows that family's existing, future and retained
    /// versions and nothing else. Authority that has no single-set form
    /// reaches nothing, so the view fails closed.
    #[must_use]
    pub fn card_objects(
        &self,
        resource: &Resource,
        action: &Action,
    ) -> Option<Vec<CardPermissionScope>> {
        self.objects(resource, action, |scope| match scope {
            PermissionScope::Card(scope) => Some(scope.clone()),
            _ => None,
        })
    }

    /// The notification destinations `action` reaches: `None` when it reaches
    /// every destination, otherwise exactly the granted ones, empty when
    /// none. A list filters by this before paging.
    #[must_use]
    pub fn destination_objects(&self, action: &Action) -> Option<Vec<DestinationId>> {
        self.objects(&Resource::Destinations, action, |scope| match scope {
            PermissionScope::Destination(destination) => Some(*destination),
            _ => None,
        })
    }

    /// The objects `pick` finds in the scopes of `action` on `resource`:
    /// `None` when the operation reaches every object. Authority that has no
    /// single-set form reaches nothing.
    fn objects<T>(
        &self,
        resource: &Resource,
        action: &Action,
        pick: impl Fn(&PermissionScope) -> Option<T>,
    ) -> Option<Vec<T>> {
        let every = Permission {
            resource: resource.clone(),
            action: action.clone(),
            scope: PermissionScope::All,
        };
        if self.contains(&every) {
            return None;
        }
        let Ok(flat) = self.flatten() else {
            return Some(Vec::new());
        };
        Some(
            flat.iter()
                .filter(|granted| {
                    granted.resource.covers(resource) && granted.action.covers(action)
                })
                .filter_map(|granted| pick(&granted.scope))
                .collect(),
        )
    }
}

impl From<PermissionSet> for EffectivePermissions {
    fn from(grants: PermissionSet) -> Self {
        Self::new(Arc::new(grants))
    }
}

/// Serialized layers of an [`EffectivePermissions`]: plain sets, never cache
/// handles.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectivePermissionsWire {
    /// The account's grants.
    grants: PermissionSet,
    /// Every restriction layer, in the order attached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ceilings: Vec<PermissionSet>,
    /// The tenant authorization revision they were read at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<i64>,
}

impl Serialize for EffectivePermissions {
    /// Writes the layers as plain sets.
    ///
    /// # Errors
    /// Returns the serializer's own error.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        EffectivePermissionsWire {
            grants: PermissionSet::clone(&self.grants),
            ceilings: self
                .ceilings
                .iter()
                .map(|set| PermissionSet::clone(set))
                .collect(),
            revision: self.revision,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EffectivePermissions {
    /// Reads the layers written by [`Self::serialize`].
    ///
    /// # Errors
    /// Returns the deserializer's error for a malformed set or unknown field.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = EffectivePermissionsWire::deserialize(deserializer)?;
        Ok(Self {
            grants: Arc::new(wire.grants),
            ceilings: wire.ceilings.into_iter().map(Arc::new).collect(),
            revision: wire.revision,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wyrd_spec::auth::{CardPermissionScope, PermissionScope};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, CardUid};

    use super::{EffectivePermissions, Permission, PermissionSet};

    fn payments() -> PermissionScope {
        PermissionScope::Card(CardPermissionScope::family(
            CardKind::Repository,
            CardName::new("payments").expect("name"),
        ))
    }

    fn payments_v1() -> PermissionScope {
        PermissionScope::Card(CardPermissionScope::version(
            CardKind::Repository,
            CardName::new("payments").expect("name"),
            CardUid::new("01927b4c-0000-7000-8000-000000000001").expect("uid"),
        ))
    }

    /// Proves layers are conjunctive: a ceiling narrows a family grant to an
    /// exact version, an empty ceiling permits nothing, a ceiling never adds
    /// what grants lack, and flattening yields the same narrowed set.
    ///
    /// # Panics
    /// Panics when a layer widens or fails to narrow authority.
    #[test]
    fn ceilings_only_restrict_current_grants() {
        let grants: PermissionSet = [
            Permission::card_read().at(payments()),
            Permission::card_write().at(payments()),
        ]
        .into_iter()
        .collect();
        let unrestricted = EffectivePermissions::from(grants);
        assert!(unrestricted.contains(&Permission::card_write().at(payments_v1())));

        let read_v1: PermissionSet = [Permission::card_read().at(payments_v1())]
            .into_iter()
            .collect();
        let restricted = unrestricted.clone().restricted_by(Arc::new(read_v1));
        assert!(restricted.contains(&Permission::card_read().at(payments_v1())));
        assert!(!restricted.contains(&Permission::card_write().at(payments_v1())));
        assert!(!restricted.contains(&Permission::card_read().at(payments())));

        let empty = unrestricted
            .clone()
            .restricted_by(Arc::new(PermissionSet::new()));
        assert!(empty.is_empty());
        assert!(!empty.contains(&Permission::card_read().at(payments_v1())));

        let wide: PermissionSet = [Permission::wildcard()].into_iter().collect();
        let capped = EffectivePermissions::from(PermissionSet::new()).restricted_by(Arc::new(wide));
        assert!(
            !capped.contains(&Permission::card_read()),
            "a ceiling grants nothing"
        );

        assert_eq!(
            restricted.flatten().expect("representable"),
            [Permission::card_read().at(payments_v1())]
                .into_iter()
                .collect()
        );
        let json = serde_json::to_value(&restricted).expect("serializes");
        let back: EffectivePermissions = serde_json::from_value(json).expect("decodes");
        assert_eq!(back, restricted);
        let revised = restricted.at_revision(7);
        let json = serde_json::to_value(&revised).expect("serializes");
        let back: EffectivePermissions = serde_json::from_value(json).expect("decodes");
        assert_eq!(back.revision(), Some(7), "a forwarded query keeps it");
    }

    /// Proves Card visibility: tenant-wide read reaches every Card, family
    /// and exact grants reach only themselves, a ceiling narrows a family
    /// grant to its exact version, and other operations' grants add nothing.
    ///
    /// # Panics
    /// Panics when a view widens or omits a granted object.
    #[test]
    fn card_objects_are_exactly_the_granted_cards() {
        use super::{Action, Resource};
        let scope = |permission: PermissionScope| match permission {
            PermissionScope::Card(scope) => scope,
            other => panic!("not a Card scope: {other:?}"),
        };
        let objects = |grants: Vec<Permission>| {
            EffectivePermissions::from(grants.into_iter().collect::<PermissionSet>())
        };

        assert_eq!(
            objects(vec![Permission::card_read()]).card_objects(&Resource::Cards, &Action::Read),
            None
        );
        let family = objects(vec![
            Permission::card_read().at(payments()),
            Permission::card_write(),
        ]);
        assert_eq!(
            family.card_objects(&Resource::Cards, &Action::Read),
            Some(vec![scope(payments())])
        );
        assert_eq!(
            objects(vec![Permission::card_write()]).card_objects(&Resource::Cards, &Action::Read),
            Some(Vec::new())
        );
        assert_eq!(
            objects(vec![Permission::destinations_read()]).destination_objects(&Action::Read),
            None
        );
        let destination = wyrd_spec::ids::DestinationId::new_v7();
        assert_eq!(
            objects(vec![
                Permission::destination(destination, Action::Read),
                Permission::destinations_write(),
            ])
            .destination_objects(&Action::Read),
            Some(vec![destination]),
            "another operation's grant adds no destination"
        );
        let narrowed = family.restricted_by(Arc::new(
            [Permission::card_read().at(payments_v1())]
                .into_iter()
                .collect(),
        ));
        assert_eq!(
            narrowed.card_objects(&Resource::Cards, &Action::Read),
            Some(vec![scope(payments_v1())])
        );
    }
}
