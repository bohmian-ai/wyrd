//! Unit tests for token verification, claim conversion, and OIDC JWKS validation.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header, Validation, encode};
use secrecy::{ExposeSecret, SecretString};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_auth_oidc::{
    ClaimMapping, ClaimPath, ClientAuth, IssuerConfigResolver, JwksCache, OidcError, TrustedIssuer,
};
use wyrd_runtime::{
    BifrostPermissionScope, BifrostTableScope, Permission, PermissionScope, PermissionSet,
};
use wyrd_runtime::{CardAttribution, Principal, PrincipalId, PrincipalKind};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::IssuerTokenPolicy;
use wyrd_spec::auth::IssuerUrl;
use wyrd_spec::auth::{
    CardAccess, FamilyRestriction, MAX_SCOPED_CARDS, WorkloadFamily, WorkloadKind,
};
use wyrd_spec::ids::{CardName, CardUid};

use super::{
    AccessTokenClaims, ActClaim, AuthError, ExternalVerifier, Kid, MAX_BEARER_TOKEN_BYTES,
    MAX_DELEGATION_DEPTH, PrincipalKindTag, TokenAudience, TokenPrincipalRef, TokenVerifier,
    WyrdAuthVerifySettings, decode_kid, public_key_from_pem, verify_eddsa, verify_eddsa_with,
};

const PRIVATE_KEY_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
const PUBLIC_KEY_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n";
/// A second Ed25519 key the verifier does not trust.
const OTHER_PRIVATE_KEY_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIByme/fpiJQ3GvvAlTUcSGe2JZmngm9PVGO0YGL1dMM/\n-----END PRIVATE KEY-----\n";

#[test]
fn verify_eddsa_roundtrips_access_token() {
    let claims = claims_with_times(now() + 3_600, now());
    let token = encode_eddsa(&claims);
    let decoded = verify_eddsa::<AccessTokenClaims>(&token, &public_key(), Some("wyrd"))
        .expect("valid token verifies");

    assert_eq!(decoded.sub, claims.sub);
    assert_eq!(decoded.principal, claims.principal);
    assert_eq!(decoded.permission_ceiling, claims.permission_ceiling);
    assert_eq!(decoded.jti, claims.jti);
}

#[test]
fn principal_ref_projects_runtime_principal() {
    let principal = Principal::new(
        principal_id(),
        PrincipalKind::Service,
        tenant_id(),
        wyrd_runtime::PermissionSet::new(),
    );

    let projected = TokenPrincipalRef::from(&principal);

    assert_eq!(projected.id, principal.id);
    assert_eq!(projected.kind, PrincipalKindTag::Service);
    assert_eq!(projected.tenant_id, principal.tenant_id);
}

#[test]
fn verify_eddsa_rejects_hs256_token() {
    let claims = claims_with_times(now() + 3_600, now());
    let token = encode_hs256(&claims);

    assert!(verify_eddsa::<AccessTokenClaims>(&token, &public_key(), Some("wyrd")).is_err());
}

#[test]
fn verify_eddsa_with_overrides_caller_algorithms() {
    let claims = claims_with_times(now() + 3_600, now());
    let token = encode_hs256(&claims);
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_aud = false;
    validation.algorithms = vec![Algorithm::HS256];

    assert!(verify_eddsa_with::<AccessTokenClaims>(&token, &public_key(), validation).is_err());
}

#[test]
fn verify_eddsa_rejects_expired() {
    let claims = claims_with_times(now() - 3_600, now() - 7_200);
    let token = encode_eddsa(&claims);

    assert!(verify_eddsa::<AccessTokenClaims>(&token, &public_key(), Some("wyrd")).is_err());
}

#[test]
fn verify_eddsa_enforces_issuer() {
    let claims = claims_with_times(now() + 3_600, now());
    let token = encode_eddsa(&claims);

    assert!(verify_eddsa::<AccessTokenClaims>(&token, &public_key(), Some("other")).is_err());
}

#[test]
fn decode_kid_reads_header() {
    let claims = claims_with_times(now() + 3_600, now());
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("k1".to_owned());
    let token = encode(&header, &claims, &private_key()).expect("test token signs");

    assert_eq!(
        decode_kid(&token).expect("kid decodes"),
        Some("k1".to_owned())
    );
}

#[test]
fn public_key_from_pem_rejects_garbage() {
    assert!(public_key_from_pem(b"not a pem").is_err());
}

#[test]
fn auth_error_is_clone() {
    fn assert_clone<T: Clone>() {}

    assert_clone::<AuthError>();
}

/// Verifies that `wyrd-auth-verify` sources stay free of `sqlx` imports.
///
/// # Panics
/// Panics when any `.rs` file under `src/` references `sqlx`.
#[test]
fn no_sqlx_in_crate() {
    wyrd_dev_fixtures::assert_no_sqlx_in_dir(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
    );
}

/// The outermost `act` is the current actor and earlier actors nest inside
/// it; verification keeps the subject as the principal and flattens the
/// actors earliest first, current actor last, each with its own root and
/// credential provenance.
///
/// # Panics
///
/// Panics when claim conversion fails, the verified principal is not the
/// subject or lacks its permission, or the delegation chain is not the two
/// actors in earliest-first order.
#[test]
fn into_verified_keeps_subject_and_orders_actors_earliest_first() {
    let (earlier_root, current_root) = (uid(1), uid(2));
    let credential = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b0c";
    let claims = AccessTokenClaims {
        principal: service_ref(),
        act: Some(Box::new(ActClaim {
            cid: Some(credential.to_owned()),
            act: Some(Box::new(act_layer(earlier_root.clone(), None))),
            ..act_layer(current_root.clone(), None)
        })),
        ..delegated_claims(vec![current_root.clone()])
    };

    let verified = claims.into_verified().expect("claims convert");

    assert_eq!(verified.principal.id, principal_id());
    assert!(verified.principal.effective_permissions.is_empty());
    assert_eq!(verified.delegation_chain.len(), 2);
    assert_eq!(
        verified.delegation_chain[0].principal.workload_uid,
        Some(earlier_root)
    );
    let current = &verified.delegation_chain[1].principal;
    assert_eq!(current.workload_uid, Some(current_root.clone()));
    assert_eq!(
        current.credential_id.map(|id| id.to_string()),
        Some(credential.to_owned())
    );
    assert_eq!(
        wyrd_runtime::owning_root(&verified.principal, &verified.delegation_chain),
        Some(&current_root)
    );
}

/// Every combination of account kind, Card access, workload root, and
/// delegation that the contract does not define is refused, and every one
/// it defines verifies to exactly the signed limit.
///
/// # Panics
/// Panics when a malformed shape verifies or a valid one is refused or
/// projects another attribution.
#[test]
fn explicit_card_access_claims_are_fail_closed() {
    let (root, member, other) = (uid(1), uid(2), uid(3));
    let scoped = |cards: Vec<CardUid>| CardAccess::Scoped { cards };
    let root_required = CardAccess::RootRequired {
        restriction: FamilyRestriction::Family(WorkloadFamily {
            kind: WorkloadKind::Service,
            name: CardName::new("checkout").expect("static name"),
        }),
    };
    let direct =
        |principal: TokenPrincipalRef, card_access: CardAccess, workload_uid| AccessTokenClaims {
            principal,
            workload_uid,
            card_access,
            ..claims_with_times(now() + 3_600, now())
        };
    let delegated = |card_access: CardAccess, act: ActClaim| AccessTokenClaims {
        card_access,
        act: Some(Box::new(act)),
        ..delegated_claims(Vec::new())
    };
    let accepted = [
        (
            "rootless user",
            direct(user_ref(), CardAccess::AnyRegistered, None),
        ),
        (
            "rootless service",
            direct(service_ref(), CardAccess::AnyRegistered, None),
        ),
        (
            "unresolved family",
            direct(service_ref(), root_required.clone(), None),
        ),
        (
            "direct root",
            direct(
                service_ref(),
                scoped(vec![root.clone(), member.clone()]),
                Some(root.clone()),
            ),
        ),
        (
            "user selected root",
            direct(user_ref(), scoped(vec![root.clone()]), Some(root.clone())),
        ),
        (
            "empty delegated",
            delegated(scoped(Vec::new()), act_layer(root.clone(), None)),
        ),
        (
            "delegated without roots",
            delegated(scoped(vec![member.clone()]), act_layer(root.clone(), None)),
        ),
    ];
    for (label, claims) in accepted {
        let verified = claims
            .into_verified()
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
        assert_eq!(
            verified.principal.card_access, claims.card_access,
            "{label}"
        );
        assert_eq!(
            verified.principal.workload_uid, claims.workload_uid,
            "{label}"
        );
    }
    assert_eq!(
        direct(
            service_ref(),
            scoped(vec![root.clone()]),
            Some(root.clone())
        )
        .into_verified()
        .expect("direct root")
        .principal
        .card_attribution(),
        CardAttribution::Scoped(std::slice::from_ref(&root))
    );

    let too_many: Vec<CardUid> = (0..=MAX_SCOPED_CARDS)
        .map(|n| uid(100 + n as u64))
        .collect();
    let refused = [
        (
            "any with root",
            direct(service_ref(), CardAccess::AnyRegistered, Some(root.clone())),
        ),
        (
            "root_required with root",
            direct(service_ref(), root_required.clone(), Some(root.clone())),
        ),
        (
            "root_required user",
            direct(user_ref(), root_required.clone(), None),
        ),
        (
            "scoped without root",
            direct(service_ref(), scoped(vec![root.clone()]), None),
        ),
        (
            "root outside scope",
            direct(
                service_ref(),
                scoped(vec![member.clone()]),
                Some(root.clone()),
            ),
        ),
        (
            "duplicate members",
            direct(
                service_ref(),
                scoped(vec![root.clone(), root.clone()]),
                Some(root.clone()),
            ),
        ),
        (
            "oversized scope",
            direct(
                service_ref(),
                scoped(too_many.clone()),
                Some(too_many[0].clone()),
            ),
        ),
        (
            "sub mismatch",
            AccessTokenClaims {
                sub: other.to_string(),
                ..direct(user_ref(), CardAccess::AnyRegistered, None)
            },
        ),
        (
            "system kind",
            direct(
                TokenPrincipalRef {
                    kind: PrincipalKindTag::System,
                    ..user_ref()
                },
                scoped(Vec::new()),
                None,
            ),
        ),
        (
            "platform kind",
            direct(
                TokenPrincipalRef {
                    kind: PrincipalKindTag::GlobalAdmin,
                    ..user_ref()
                },
                CardAccess::AnyRegistered,
                None,
            ),
        ),
        (
            "delegated any",
            delegated(CardAccess::AnyRegistered, act_layer(root.clone(), None)),
        ),
        (
            "delegated root_required",
            delegated(root_required, act_layer(root.clone(), None)),
        ),
        (
            "delegated top-level cid",
            AccessTokenClaims {
                cid: Some("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b0c".to_owned()),
                ..delegated(scoped(Vec::new()), act_layer(root.clone(), None))
            },
        ),
        (
            "user actor",
            delegated(
                scoped(Vec::new()),
                ActClaim {
                    principal: user_ref(),
                    ..act_layer(root.clone(), None)
                },
            ),
        ),
        (
            "foreign actor",
            delegated(
                scoped(Vec::new()),
                ActClaim {
                    principal: TokenPrincipalRef {
                        tenant_id: DataTenantId::new_v7(),
                        ..service_ref()
                    },
                    ..act_layer(root.clone(), None)
                },
            ),
        ),
        (
            "actor sub mismatch",
            delegated(
                scoped(Vec::new()),
                ActClaim {
                    sub: other.to_string(),
                    ..act_layer(root.clone(), None)
                },
            ),
        ),
    ];
    for (label, claims) in refused {
        assert!(
            matches!(claims.into_verified(), Err(AuthError::InvalidToken)),
            "{label} must be refused"
        );
    }

    let mut wire =
        serde_json::to_value(claims_with_times(now() + 3_600, now())).expect("claims serialize");
    for removed in [
        serde_json::json!({"card_access": null}),
        serde_json::json!({"principal": {"card_ref_scope": []}}),
        serde_json::json!({"principal": {"kind": "agent"}}),
        serde_json::json!({"card_access": {"mode": "scoped", "cards": ["not-a-uid"]}}),
    ] {
        let mut candidate = wire.clone();
        merge(&mut candidate, &removed);
        assert!(
            serde_json::from_value::<AccessTokenClaims>(candidate).is_err(),
            "{removed} must not decode"
        );
    }
    wire.as_object_mut().expect("object").remove("card_access");
    assert!(serde_json::from_value::<AccessTokenClaims>(wire).is_err());
}

/// Merge `patch` into `target`, recursing into objects.
fn merge(target: &mut serde_json::Value, patch: &serde_json::Value) {
    match (target, patch) {
        (serde_json::Value::Object(target), serde_json::Value::Object(patch)) => {
            for (key, value) in patch {
                merge(
                    target.entry(key.clone()).or_insert(serde_json::Value::Null),
                    value,
                );
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

#[test]
fn into_verified_rejects_delegation_depth_over_max() {
    let claims = AccessTokenClaims {
        act: Some(Box::new(act_chain(MAX_DELEGATION_DEPTH + 1))),
        ..delegated_claims(Vec::new())
    };

    let result = claims.into_verified();

    assert!(matches!(result, Err(AuthError::DelegationDepthExceeded)));
}

#[test]
fn into_verified_accepts_delegation_depth_at_max() {
    let claims = AccessTokenClaims {
        act: Some(Box::new(act_chain(MAX_DELEGATION_DEPTH))),
        ..delegated_claims(Vec::new())
    };

    let result = claims.into_verified();

    assert!(result.is_ok());
}

// -------------------------------------------------------------------------
// Claim-built principals
// -------------------------------------------------------------------------

/// The verifier produces identity, never authority: the principal holds no
/// permissions whatever the token says, the credential attribution
/// survives, and a signed ceiling — absent, empty, or scoped — rides
/// beside it unchanged.
#[test]
fn token_verifier_carries_identity_and_ceiling_but_no_authority() {
    let credential = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b0c";
    let claims = AccessTokenClaims {
        cid: Some(credential.to_owned()),
        ..claims_with_times(now() + 3_600, now())
    };
    let token = SecretString::from(encode_eddsa_with_kid(&claims));

    let verified = verifier(WyrdAuthVerifySettings::default())
        .verify(&token, &tenant_id())
        .expect("valid token verifies");

    assert_eq!(verified.principal.id, principal_id());
    assert_eq!(verified.principal.tenant_id, tenant_id());
    assert!(verified.principal.effective_permissions.is_empty());
    assert!(
        !verified
            .principal
            .effective_permissions
            .contains(&Permission::card_read())
    );
    assert_eq!(verified.permission_ceiling, None);
    assert_eq!(
        verified.principal.credential_id.map(|id| id.to_string()),
        Some(credential.to_owned())
    );

    for ceiling in [
        PermissionSet::new(),
        PermissionSet::from_iter([Permission::card_read()]),
    ] {
        let claims = AccessTokenClaims {
            permission_ceiling: Some(ceiling.clone()),
            ..claims_with_times(now() + 3_600, now())
        };
        let token = SecretString::from(encode_eddsa_with_kid(&claims));
        let verified = verifier(WyrdAuthVerifySettings::default())
            .verify(&token, &tenant_id())
            .expect("restricted token verifies");
        assert_eq!(verified.permission_ceiling, Some(ceiling));
        assert!(verified.principal.effective_permissions.is_empty());
    }
}

/// A token naming another contract version, or carrying the removed
/// `permissions` or `roles` claims, is refused: there is no old-token
/// reader.
#[test]
fn token_verifier_refuses_other_versions_and_removed_claims() {
    let claims = AccessTokenClaims {
        version: 1,
        ..claims_with_times(now() + 3_600, now())
    };
    let token = SecretString::from(encode_eddsa_with_kid(&claims));
    let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &tenant_id());
    assert!(matches!(result, Err(AuthError::InvalidToken)), "{result:?}");

    for (field, value) in [
        (
            "permissions",
            serde_json::json!([{"resource": "cards", "action": "read", "scope": "all"}]),
        ),
        ("roles", serde_json::json!(["viewer"])),
    ] {
        let mut claims = serde_json::to_value(claims_with_times(now() + 3_600, now()))
            .expect("claims serialize");
        claims[field] = value;
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("k1".to_owned());
        let token = encode(&header, &claims, &private_key()).expect("test token signs");
        let result = verifier(WyrdAuthVerifySettings::default())
            .verify(&SecretString::from(token), &tenant_id());
        assert!(
            matches!(result, Err(AuthError::Jwt(_))),
            "{field}: {result:?}"
        );
    }
}

/// The `permission_ceiling` claim round-trips through signing and decoding.
#[test]
fn access_token_claims_round_trip_ceiling() {
    let claims = AccessTokenClaims {
        permission_ceiling: Some(PermissionSet::from_iter([Permission::card_read()])),
        ..claims_with_times(now() + 3_600, now())
    };
    let decoded = verify_eddsa_with::<AccessTokenClaims>(
        &encode_eddsa(&claims),
        &public_key(),
        wyrd_validation(),
    )
    .expect("valid token decodes");

    assert_eq!(decoded, claims);
}

/// A token signed by a key other than the named deployment key fails.
#[test]
fn token_verifier_rejects_wrong_signature() {
    let other = EncodingKey::from_ed_pem(OTHER_PRIVATE_KEY_PEM).expect("other key parses");
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("k1".to_owned());
    let token = encode(&header, &claims_with_times(now() + 3_600, now()), &other)
        .expect("test token signs");

    let result = verifier(WyrdAuthVerifySettings::default())
        .verify(&SecretString::from(token), &tenant_id());

    assert!(matches!(result, Err(AuthError::Jwt(_))), "{result:?}");
}

/// A token from another issuer fails.
#[test]
fn token_verifier_rejects_wrong_issuer() {
    let claims = AccessTokenClaims {
        iss: "other".to_owned(),
        ..claims_with_times(now() + 3_600, now())
    };
    let token = SecretString::from(encode_eddsa_with_kid(&claims));

    let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &tenant_id());

    assert!(matches!(result, Err(AuthError::Jwt(_))), "{result:?}");
}

/// A token for another audience fails.
#[test]
fn token_verifier_rejects_wrong_audience() {
    let claims = AccessTokenClaims {
        aud: "not-wyrd".to_owned(),
        ..claims_with_times(now() + 3_600, now())
    };
    let token = SecretString::from(encode_eddsa_with_kid(&claims));

    let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &tenant_id());

    assert!(matches!(result, Err(AuthError::Jwt(_))), "{result:?}");
}

/// A Bifrost-audience token verifies only on the Bifrost surface, while a
/// `wyrd` token verifies on both, so a delegated Bifrost token cannot be
/// replayed against a general Wyrd surface.
///
/// # Panics
///
/// Panics when the Bifrost token verifies on the `wyrd` surface, or either
/// token fails to verify on the Bifrost surface.
#[test]
fn bifrost_audience_is_accepted_only_on_the_bifrost_surface() {
    let bifrost = SecretString::from(encode_eddsa_with_kid(&AccessTokenClaims {
        aud: TokenAudience::Bifrost.as_str().to_owned(),
        ..claims_with_times(now() + 3_600, now())
    }));
    let wyrd = SecretString::from(encode_eddsa_with_kid(&claims_with_times(
        now() + 3_600,
        now(),
    )));
    let verifier = verifier(WyrdAuthVerifySettings::default());

    assert!(matches!(
        verifier.verify(&bifrost, &tenant_id()),
        Err(AuthError::Jwt(_))
    ));
    assert!(
        verifier
            .verify_on(&bifrost, &tenant_id(), TokenAudience::Bifrost)
            .is_ok()
    );
    assert!(
        verifier
            .verify_on(&wyrd, &tenant_id(), TokenAudience::Bifrost)
            .is_ok()
    );
}

/// An expired token fails as expired, with no skew allowance.
#[test]
fn token_verifier_rejects_expired_token() {
    let token = SecretString::from(encode_eddsa_with_kid(&claims_with_times(
        now() - 1,
        now() - 301,
    )));
    let settings = WyrdAuthVerifySettings {
        allowed_clock_skew: Duration::ZERO,
    };

    let result = verifier(settings).verify(&token, &tenant_id());

    assert!(matches!(result, Err(AuthError::TokenExpired)), "{result:?}");
}

/// A signed token whose ceiling is not a valid permission set fails.
#[test]
fn token_verifier_rejects_malformed_ceiling() {
    let mut claims =
        serde_json::to_value(claims_with_times(now() + 3_600, now())).expect("claims serialize");
    claims["permission_ceiling"] = serde_json::json!([{ "resource": "nope" }]);
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("k1".to_owned());
    let token = encode(&header, &claims, &private_key()).expect("test token signs");

    let result = verifier(WyrdAuthVerifySettings::default())
        .verify(&SecretString::from(token), &tenant_id());

    assert!(matches!(result, Err(AuthError::Jwt(_))), "{result:?}");
}

/// A valid token for one tenant is refused under another.
#[test]
fn token_verifier_rejects_cross_tenant_token() {
    let token = SecretString::from(encode_eddsa_with_kid(&claims_with_times(
        now() + 3_600,
        now(),
    )));
    let wrong_tenant = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b09"
        .parse()
        .expect("static tenant id is valid");

    let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &wrong_tenant);

    assert!(matches!(result, Err(AuthError::InvalidToken)));
}

/// An accepted token is remembered for its surface until its `exp`; at
/// `exp` the entry is no longer used and is removed.
#[test]
fn an_accepted_token_is_remembered_until_it_expires() {
    let token = SecretString::from(encode_eddsa_with_kid(&claims_with_times(
        now() + 3_600,
        now(),
    )));
    let verifier = verifier(WyrdAuthVerifySettings::default());
    let digest = TokenVerifier::digest(token.expose_secret(), TokenAudience::Wyrd);

    let verified = verifier
        .verify(&token, &tenant_id())
        .expect("valid token verifies");

    let remembered = verifier
        .remembered(&digest, Utc::now())
        .expect("an accepted token is remembered");
    assert_eq!(remembered.principal.id, verified.principal.id);
    assert_eq!(
        verifier
            .verify(&token, &tenant_id())
            .expect("a remembered token verifies")
            .exp,
        verified.exp
    );
    assert!(verifier.remembered(&digest, verified.exp).is_none());
    assert!(verifier.verified.lock().expect("unpoisoned").is_empty());
}

/// A token remembered for one tenant or surface does not answer for
/// another, and a refusal is never remembered.
#[test]
fn a_remembered_token_answers_only_its_tenant_and_surface() {
    let token = SecretString::from(encode_eddsa_with_kid(&claims_with_times(
        now() + 3_600,
        now(),
    )));
    let wrong_tenant = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b09"
        .parse()
        .expect("static tenant id is valid");
    let verifier = verifier(WyrdAuthVerifySettings::default());
    verifier
        .verify(&token, &tenant_id())
        .expect("valid token verifies");

    assert!(matches!(
        verifier.verify(&token, &wrong_tenant),
        Err(AuthError::InvalidToken)
    ));
    assert!(
        verifier
            .remembered(
                &TokenVerifier::digest(token.expose_secret(), TokenAudience::Bifrost),
                Utc::now()
            )
            .is_none()
    );
    assert_eq!(verifier.verified.lock().expect("unpoisoned").len(), 1);
}

/// Warm-cache lookup hits only on the verified surface before `exp` and
/// never crosses surfaces or serves expired entries.
#[test]
fn verify_cached_on_enforces_surface_and_expiry() {
    let mut bifrost_claims = claims_with_times(now() + 3_600, now());
    bifrost_claims.aud = TokenAudience::Bifrost.as_str().to_owned();
    let token = SecretString::from(encode_eddsa_with_kid(&bifrost_claims));
    let verifier = verifier(WyrdAuthVerifySettings::default());

    assert!(
        verifier
            .verify_cached_on(&token, TokenAudience::Bifrost)
            .is_none(),
        "uncached token misses"
    );
    let verified = verifier
        .verify_on(&token, &tenant_id(), TokenAudience::Bifrost)
        .expect("bifrost token verifies on bifrost surface");
    let cached = verifier
        .verify_cached_on(&token, TokenAudience::Bifrost)
        .expect("verified token hits warm cache on same surface");
    assert_eq!(cached.principal.id, verified.principal.id);
    assert_eq!(cached.principal.tenant_id, tenant_id());
    assert!(
        verifier
            .verify_cached_on(&token, TokenAudience::Wyrd)
            .is_none(),
        "cached bifrost token must miss on wyrd surface"
    );
    assert!(
        matches!(
            verifier.verify_on(&token, &tenant_id(), TokenAudience::Wyrd),
            Err(AuthError::InvalidToken | AuthError::Jwt(_))
        ),
        "bifrost-only token must fail verification on wyrd surface"
    );

    let digest = TokenVerifier::digest(token.expose_secret(), TokenAudience::Bifrost);
    assert!(
        verifier.remembered(&digest, verified.exp).is_none(),
        "entry at or past exp is rejected and evicted"
    );
    assert!(
        verifier
            .verify_cached_on(&token, TokenAudience::Bifrost)
            .is_none(),
        "evicted entry no longer hits warm cache"
    );
}

/// An oversized bearer is refused before any decoding.
#[test]
fn token_verifier_rejects_oversize_token() {
    let token = SecretString::from("x".repeat(MAX_BEARER_TOKEN_BYTES + 1));

    let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &tenant_id());

    assert!(matches!(result, Err(AuthError::BadTokenFormat)));
}

/// Every signed `system` claim set is refused, including the two shapes
/// the server once minted for result writes and Drift reads, because the
/// SYSTEM principal is an attribution identity that never holds a token.
///
/// # Panics
/// Panics when any `system` claim set verifies.
#[test]
fn token_verifier_refuses_every_system_claim_set() {
    let write = system_claims();
    let read = AccessTokenClaims {
        permission_ceiling: Some(PermissionSet::from_iter([Permission {
            scope: PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
                catalog: "bifrost".to_owned(),
                schema: "drift".to_owned(),
                table_uid: uuid::Uuid::now_v7(),
            })),
            ..Permission::bifrost_query_read()
        }])),
        ..write.clone()
    };
    let unscoped = AccessTokenClaims {
        card_access: CardAccess::Scoped { cards: Vec::new() },
        workload_uid: None,
        ..write.clone()
    };
    for (label, claims) in [("write", write), ("read", read), ("unscoped", unscoped)] {
        let token = SecretString::from(encode_eddsa_with_kid(&claims));
        let result = verifier(WyrdAuthVerifySettings::default()).verify(&token, &tenant_id());
        assert!(
            matches!(result, Err(AuthError::InvalidToken)),
            "{label}: {result:?}"
        );
    }
}

/// A SYSTEM identity can never appear as a delegation layer: it holds no
/// credential and takes part in no delegation or impersonation flow.
///
/// # Panics
/// Panics when a chain naming a SYSTEM layer resolves.
#[test]
fn into_verified_rejects_system_delegation_layer() {
    let claims = AccessTokenClaims {
        act: Some(Box::new(ActClaim {
            principal: system_claims().principal,
            ..act_layer(uid(1), None)
        })),
        ..delegated_claims(Vec::new())
    };

    let result = claims.into_verified();

    assert!(matches!(result, Err(AuthError::InvalidToken)), "{result:?}");
}

/// Build the claim set the server once minted for the SYSTEM result
/// writer: no roles, credential, or delegation; exactly
/// `bifrost_record:write`; and a scope of exactly one Verifier.
fn system_claims() -> AccessTokenClaims {
    let verifier = uid(11);
    AccessTokenClaims {
        principal: TokenPrincipalRef {
            kind: PrincipalKindTag::System,
            ..user_ref()
        },
        permission_ceiling: Some(PermissionSet::from_iter([
            Permission::bifrost_record_write(),
        ])),
        card_access: CardAccess::Scoped {
            cards: vec![verifier.clone()],
        },
        workload_uid: Some(verifier),
        ..claims_with_times(now() + 300, now())
    }
}

/// A deterministic UUIDv7 Card UID distinguished by `n`.
///
/// # Panics
/// Panics when the static UID is invalid.
fn uid(n: u64) -> CardUid {
    CardUid::new(format!("01890f28-7c4a-7cc3-98e7-{n:012x}")).expect("static uid is valid")
}

/// A direct Service subject delegated to by one current actor, with
/// `cards` as the effective intersection.
fn delegated_claims(cards: Vec<CardUid>) -> AccessTokenClaims {
    AccessTokenClaims {
        principal: service_ref(),
        card_access: CardAccess::Scoped { cards },
        act: Some(Box::new(act_layer(uid(9), None))),
        ..claims_with_times(now() + 3_600, now())
    }
}

/// One Service actor layer running under `root`.
fn act_layer(root: CardUid, act: Option<Box<ActClaim>>) -> ActClaim {
    ActClaim {
        sub: principal_id().to_string(),
        principal: service_ref(),
        workload_uid: root,
        cid: None,
        act,
    }
}

/// Validation matching [`TokenVerifier`]'s tenant access-token policy.
fn wyrd_validation() -> Validation {
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.set_issuer(&["wyrd"]);
    validation.set_audience(&[TokenAudience::Wyrd.as_str()]);
    validation
}

/// Build valid `wyrd`-audience user access-token claims for this tenant with
/// the given `exp` and `iat` (Unix seconds).
///
/// Tests override single fields with struct-update syntax to present exactly
/// the defect under test; everything else stays verifiable.
fn claims_with_times(exp: usize, iat: usize) -> AccessTokenClaims {
    AccessTokenClaims {
        version: super::ACCESS_TOKEN_VERSION,
        sub: principal_id().to_string(),
        principal: user_ref(),
        permission_ceiling: None,
        workload_uid: None,
        card_access: CardAccess::AnyRegistered,
        act: None,
        aud: TokenAudience::Wyrd.as_str().to_owned(),
        exp,
        iat,
        iss: "wyrd".to_owned(),
        jti: "01K00000000000000000000000".to_owned(),
        cid: None,
    }
}

fn private_key() -> EncodingKey {
    EncodingKey::from_ed_pem(PRIVATE_KEY_PEM).expect("test private key parses")
}

fn public_key() -> jsonwebtoken::DecodingKey {
    public_key_from_pem(PUBLIC_KEY_PEM).expect("test public key parses")
}

fn encode_eddsa(claims: &AccessTokenClaims) -> String {
    encode(&Header::new(Algorithm::EdDSA), claims, &private_key()).expect("test token signs")
}

fn encode_eddsa_with_kid(claims: &AccessTokenClaims) -> String {
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("k1".to_owned());
    encode(&header, claims, &private_key()).expect("test token signs")
}

fn encode_hs256(claims: &AccessTokenClaims) -> String {
    encode(
        &Header::new(Algorithm::HS256),
        claims,
        &EncodingKey::from_secret(b"secret"),
    )
    .expect("test token signs")
}

fn principal_id() -> PrincipalId {
    "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00"
        .parse()
        .expect("static principal id is valid")
}

fn user_ref() -> TokenPrincipalRef {
    TokenPrincipalRef {
        id: principal_id(),
        kind: PrincipalKindTag::User,
        tenant_id: tenant_id(),
    }
}

fn service_ref() -> TokenPrincipalRef {
    TokenPrincipalRef {
        kind: PrincipalKindTag::Service,
        ..user_ref()
    }
}

fn tenant_id() -> DataTenantId {
    "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b01"
        .parse()
        .expect("static tenant id is valid")
}

fn now() -> usize {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is after unix epoch")
        .as_secs();
    usize::try_from(secs).expect("unix seconds fit in usize")
}

fn act_chain(depth: usize) -> ActClaim {
    let mut act = act_layer(uid(1), None);
    for _ in 1..depth {
        act = act_layer(uid(1), Some(Box::new(act)));
    }
    act
}

fn verifier(settings: WyrdAuthVerifySettings) -> TokenVerifier {
    let mut keys = HashMap::new();
    keys.insert(
        Kid::new("k1").expect("kid is valid"),
        Arc::new(public_key()),
    );
    TokenVerifier::new(keys, "wyrd", settings)
}

/// DB-free stub `IssuerConfigResolver` for the crate's own unit tests.
///
/// Holds a fixed set of trusted issuers and filters them by tenant, mirroring
/// the tenant-scoping that the production Postgres resolver enforces via RLS.
#[derive(Debug, Default)]
struct StubIssuerResolver {
    issuers: Vec<TrustedIssuer>,
}

impl StubIssuerResolver {
    fn new(issuers: Vec<TrustedIssuer>) -> Self {
        Self { issuers }
    }
}

impl IssuerConfigResolver for StubIssuerResolver {
    fn trusted_issuers(
        &self,
        tenant: &DataTenantId,
    ) -> impl std::future::Future<Output = Result<Vec<TrustedIssuer>, OidcError>> + Send {
        let issuers: Vec<TrustedIssuer> = self
            .issuers
            .iter()
            .filter(|ti| &ti.tenant_id == tenant)
            .cloned()
            .collect();
        async move { Ok(issuers) }
    }
}

// -------------------------------------------------------------------------
// External verify helpers
// -------------------------------------------------------------------------

// Ed25519 public key x-component matching PRIVATE_KEY_PEM / PUBLIC_KEY_PEM.
const ED_X: &str = "WhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ-DZ8Vw";
const EXTERNAL_ISSUER: &str = "https://test-idp.example.com";
const EXTERNAL_AUDIENCE: &str = "wyrd-client-id";
const EXTERNAL_KID: &str = "ext-key-1";

fn ed_jwks_json(kid: &str) -> serde_json::Value {
    serde_json::json!({
        "keys": [{
            "kty": "OKP",
            "crv": "Ed25519",
            "kid": kid,
            "x": ED_X
        }]
    })
}

fn external_claims(iss: &str, aud: &str, exp: usize, iat: usize) -> serde_json::Value {
    serde_json::json!({
        "sub": "ext-user@idp.example.com",
        "email": "ext@example.com",
        "groups": ["viewer"],
        "iss": iss,
        "aud": aud,
        "exp": exp,
        "iat": iat,
    })
}

fn encode_external_token(claims: &serde_json::Value, kid: &str) -> String {
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some(kid.to_owned());
    encode(&header, claims, &private_key()).expect("external test token signs")
}

fn make_jwks_cache() -> Arc<JwksCache> {
    // The workspace reqwest has no built-in Rustls provider; production
    // installs Wyrd's before building clients, so each test process must too.
    wyrd_tls::install_crypto_provider().expect("Wyrd owns the Rustls provider");
    Arc::new(JwksCache::new(
        wyrd_auth_oidc::ScreenedHttp::allowing_internal(),
        Duration::from_mins(5),
        Duration::from_secs(5),
    ))
}

fn make_claim_mapping() -> ClaimMapping {
    ClaimMapping {
        subject: ClaimPath::new("sub"),
        email: Some(ClaimPath::new("email")),
        groups: Some(ClaimPath::new("groups")),
    }
}

fn make_trusted_issuer(
    tenant_id: DataTenantId,
    issuer: IssuerUrl,
    audience: &str,
    jwks_uri: url::Url,
) -> TrustedIssuer {
    TrustedIssuer {
        tenant_id,
        issuer: issuer.clone(),
        jwks_uri,
        expected_audience: audience.to_owned(),
        client_id: "wyrd".to_owned(),
        client_auth: ClientAuth::PrivateKeyJwt,
        claim_mapping: make_claim_mapping(),
        group_role_map: std::collections::HashMap::new(),
        default_roles: Vec::new(),
        principal_kind: IssuerTokenPolicy::Human,
        jwks_ttl: Duration::from_hours(1),
    }
}

fn with_external_issuer(
    trusted: TrustedIssuer,
    jwks: Arc<JwksCache>,
) -> ExternalVerifier<StubIssuerResolver> {
    let stub = Arc::new(StubIssuerResolver::new(vec![trusted]));
    ExternalVerifier::new(jwks, stub, WyrdAuthVerifySettings::default())
}

// -------------------------------------------------------------------------
// External verify tests
// -------------------------------------------------------------------------

#[tokio::test]
async fn verify_external_happy_path_returns_verified_identity_not_principal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
        .mount(&server)
        .await;

    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();
    let trusted = make_trusted_issuer(tid, issuer.clone(), EXTERNAL_AUDIENCE, jwks_uri);
    let v = with_external_issuer(trusted, make_jwks_cache());

    let claims = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
    let token = encode_external_token(&claims, EXTERNAL_KID);

    let identity = v
        .verify_external(&tid, &token)
        .await
        .expect("external happy path should succeed");

    assert_eq!(identity.issuer, issuer);
    assert_eq!(identity.tenant_id, tid);
    assert_eq!(identity.subject, "ext-user@idp.example.com");
    assert_eq!(identity.email.as_deref(), Some("ext@example.com"));
    assert_eq!(identity.groups, vec!["viewer"]);
}

#[tokio::test]
async fn verify_external_tenant_isolation_wrong_audience_is_invalid_token() {
    // Same issuer registered under two tenants with different audiences.
    // Token signed for tenant A (aud-for-a) presented under tenant B → InvalidToken.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
        .mount(&server)
        .await;

    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tenant_a = tenant_id();
    let tenant_b: DataTenantId = "01890f28-7c4a-7001-98e7-4f4a3c2d1b02"
        .parse()
        .expect("static tenant id is valid");

    let trusted_a = make_trusted_issuer(tenant_a, issuer.clone(), "aud-for-a", jwks_uri.clone());
    let trusted_b = make_trusted_issuer(tenant_b, issuer.clone(), "aud-for-b", jwks_uri);

    let stub = Arc::new(StubIssuerResolver::new(vec![trusted_a, trusted_b]));
    let jwks = make_jwks_cache();
    let v = ExternalVerifier::new(jwks, stub, WyrdAuthVerifySettings::default());

    // Token signed with aud-for-a.
    let claims_a = external_claims(EXTERNAL_ISSUER, "aud-for-a", now() + 3_600, now());
    let token = encode_external_token(&claims_a, EXTERNAL_KID);

    // Presented under tenant A → ok.
    v.verify_external(&tenant_a, &token)
        .await
        .expect("tenant A with its own audience should succeed");

    // Presented under tenant B → InvalidToken (audience mismatch).
    let result = v.verify_external(&tenant_b, &token).await;
    assert!(
        matches!(result, Err(AuthError::InvalidToken)),
        "wrong tenant presentation should be InvalidToken"
    );
}

#[tokio::test]
async fn verify_external_unknown_tenant_issuer_pair_returns_invalid_token() {
    // Empty resolver — the (tenant, iss) pair is not trusted.
    let stub = Arc::new(StubIssuerResolver::default());
    let jwks = make_jwks_cache();
    let v = ExternalVerifier::new(jwks, stub, WyrdAuthVerifySettings::default());

    let claims = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
    let token = encode_external_token(&claims, EXTERNAL_KID);

    let result = v.verify_external(&tenant_id(), &token).await;
    assert!(
        matches!(result, Err(AuthError::InvalidToken)),
        "untrusted issuer should be InvalidToken"
    );
}

#[tokio::test]
async fn verify_external_wrong_audience_returns_invalid_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
        .mount(&server)
        .await;

    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();
    let trusted = make_trusted_issuer(tid, issuer, EXTERNAL_AUDIENCE, jwks_uri);
    let v = with_external_issuer(trusted, make_jwks_cache());

    let claims = external_claims(EXTERNAL_ISSUER, "wrong-audience", now() + 3_600, now());
    let token = encode_external_token(&claims, EXTERNAL_KID);

    let result = v.verify_external(&tid, &token).await;
    assert!(
        matches!(result, Err(AuthError::InvalidToken)),
        "wrong audience should be InvalidToken"
    );
}

#[tokio::test]
async fn verify_external_expired_token_returns_token_expired() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
        .mount(&server)
        .await;

    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();
    let settings = WyrdAuthVerifySettings {
        allowed_clock_skew: Duration::ZERO,
    };
    let trusted = make_trusted_issuer(tid, issuer, EXTERNAL_AUDIENCE, jwks_uri);
    let stub = Arc::new(StubIssuerResolver::new(vec![trusted]));
    let v = ExternalVerifier::new(make_jwks_cache(), stub, settings);

    let claims = external_claims(
        EXTERNAL_ISSUER,
        EXTERNAL_AUDIENCE,
        now() - 3_600,
        now() - 7_200,
    );
    let token = encode_external_token(&claims, EXTERNAL_KID);

    let result = v.verify_external(&tid, &token).await;
    assert!(
        matches!(result, Err(AuthError::TokenExpired)),
        "expired token should be TokenExpired"
    );
}

#[tokio::test]
async fn verify_external_jwks_unreachable_returns_verify_unavailable() {
    let jwks_uri: url::Url = "http://127.0.0.1:1/jwks"
        .parse()
        .expect("static uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();
    let trusted = make_trusted_issuer(tid, issuer, EXTERNAL_AUDIENCE, jwks_uri);
    let v = with_external_issuer(trusted, make_jwks_cache());

    let claims = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
    let token = encode_external_token(&claims, EXTERNAL_KID);

    let result = v.verify_external(&tid, &token).await;
    assert!(
        matches!(result, Err(AuthError::VerifyUnavailable)),
        "unreachable JWKS endpoint should be VerifyUnavailable"
    );
}

#[tokio::test]
async fn verify_external_unknown_kid_refetches_and_succeeds_after_rotation() {
    let server = MockServer::start().await;
    let old_kid = "old-ext-key";
    let new_kid = "new-ext-key";

    // First fetch: serve old key set.
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(old_kid)))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    // Second fetch (refetch after unknown kid): serve new key set.
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(new_kid)))
        .mount(&server)
        .await;

    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();

    // Populate the cache with the old key set by requesting the old kid first.
    let jwks = make_jwks_cache();
    let trusted_for_old =
        make_trusted_issuer(tid, issuer.clone(), EXTERNAL_AUDIENCE, jwks_uri.clone());
    let stub = Arc::new(StubIssuerResolver::new(vec![trusted_for_old]));
    {
        let v = ExternalVerifier::new(
            Arc::clone(&jwks),
            Arc::clone(&stub),
            WyrdAuthVerifySettings::default(),
        );
        let old_claims = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
        let old_token = encode_external_token(&old_claims, old_kid);
        v.verify_external(&tid, &old_token)
            .await
            .expect("old kid should resolve");
    }

    // Now create a new verifier sharing the same JWKS cache, but the token
    // uses new_kid. The cache has the old key set; new_kid is unknown →
    // triggers one refetch → found in the new key set → success.
    let trusted_for_new = make_trusted_issuer(tid, issuer, EXTERNAL_AUDIENCE, jwks_uri);
    let stub2 = Arc::new(StubIssuerResolver::new(vec![trusted_for_new]));
    let v2 = ExternalVerifier::new(Arc::clone(&jwks), stub2, WyrdAuthVerifySettings::default());
    let new_claims = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
    let new_token = encode_external_token(&new_claims, new_kid);
    v2.verify_external(&tid, &new_token)
        .await
        .expect("new kid should resolve after one JWKS refetch");
}

/// A workload assertion needs no `iat`, while the shared workload entry
/// still refuses a missing `iss` or `aud` (RFC 7523 §3) or a future `nbf`.
#[tokio::test]
async fn workload_assertion_requires_binding_claims() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
        .mount(&server)
        .await;
    let jwks_uri: url::Url = format!("{}/jwks", server.uri())
        .parse()
        .expect("wiremock uri is valid");
    let issuer = IssuerUrl::new(EXTERNAL_ISSUER).expect("test issuer is valid");
    let tid = tenant_id();
    let trusted = make_trusted_issuer(tid, issuer, EXTERNAL_AUDIENCE, jwks_uri);
    let v = with_external_issuer(trusted, make_jwks_cache());
    let valid = external_claims(EXTERNAL_ISSUER, EXTERNAL_AUDIENCE, now() + 3_600, now());
    // Re-signs the valid claims with `key` set to `value`, or removed.
    let variant = |key: &str, value: Option<serde_json::Value>| {
        let mut claims = valid.clone();
        let object = claims.as_object_mut().expect("claims are an object");
        match value {
            Some(value) => object.insert(key.to_owned(), value),
            None => object.remove(key),
        };
        encode_external_token(&claims, EXTERNAL_KID)
    };
    let future = Some((now() + 3_000).into());

    v.verify_external(&tid, &variant("iat", None))
        .await
        .expect("a workload assertion without iat stays valid");
    assert!(
        v.verify_external(&tid, &variant("nbf", future))
            .await
            .is_err(),
        "a workload assertion with a future nbf is refused"
    );
    for claim in ["iss", "aud"] {
        assert!(
            v.verify_external(&tid, &variant(claim, None))
                .await
                .is_err(),
            "a workload assertion missing {claim} is refused (RFC 7523 §3)"
        );
    }
}
