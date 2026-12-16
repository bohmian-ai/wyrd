//! Redux Bifrost namespace enum, including caller-owned datasets.

use iceberg::NamespaceIdent;

/// Closed set of Bifrost logical namespaces a table may belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BifrostNamespace {
    /// `bifrost.system` — retained audit history.
    Audit,
    /// `bifrost.bifrost` — Bifrost's own operational tables.
    Bifrost,
    /// `bifrost.traces` — OpenTelemetry spans.
    Traces,
    /// `bifrost.metrics` — OpenTelemetry metric points.
    Metrics,
    /// `bifrost.logs` — OpenTelemetry log records.
    Logs,
    /// `bifrost.drift` — Drift observations and per-feature result details.
    Drift,
    /// `bifrost.verification` — the shared per-run Verifier verdict table.
    Verification,
    /// `bifrost.datasets` — caller-owned dynamic tables.
    Datasets, // Redux-only variant for dynamic table namespace
    /// Gateway capture tables such as `bifrost.gateway.calls`.
    Gateway,
    /// `bifrost.storage` — the completed uploaded-object inventory.
    Storage,
    /// `bifrost.experiments` — Experiment tracking history.
    Experiments,
    /// `bifrost.rum` — browser real-user monitoring events.
    Rum,
    /// `bifrost.github` — admitted pull request review generations.
    Github,
}

impl BifrostNamespace {
    /// All known namespaces. Adding a variant here causes a compile error at every
    /// `match` that is missing a branch — the exhaustiveness guard.
    pub const ALL: [Self; 13] = [
        Self::Audit,
        Self::Bifrost,
        Self::Traces,
        Self::Metrics,
        Self::Logs,
        Self::Drift,
        Self::Verification,
        Self::Datasets,
        Self::Gateway,
        Self::Storage,
        Self::Experiments,
        Self::Rum,
        Self::Github,
    ];

    /// The wire namespace string (e.g. `"bifrost.traces"`) every FQN is built from.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audit => "bifrost.system",
            Self::Bifrost => "bifrost.bifrost",
            Self::Traces => "bifrost.traces",
            Self::Metrics => "bifrost.metrics",
            Self::Logs => "bifrost.logs",
            Self::Drift => "bifrost.drift",
            Self::Verification => "bifrost.verification",
            Self::Datasets => "bifrost.datasets",
            Self::Gateway => "bifrost.gateway",
            Self::Storage => "bifrost.storage",
            Self::Experiments => "bifrost.experiments",
            Self::Rum => "bifrost.rum",
            Self::Github => "bifrost.github",
        }
    }

    /// Parse a wire namespace string (e.g. `"bifrost.bifrost"`) into the enum.
    /// Returns `None` for unknown namespaces.
    pub fn from_wire(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|ns| ns.as_str() == s)
    }

    /// Map a [`DomainTable::NAMESPACE`] short segment (e.g. `"traces"`) to the enum.
    /// Returns `None` for unknown segments.
    pub fn from_domain_namespace(segment: &str) -> Option<Self> {
        match segment {
            "system" => Some(Self::Audit),
            "bifrost" => Some(Self::Bifrost),
            "traces" => Some(Self::Traces),
            "metrics" => Some(Self::Metrics),
            "logs" => Some(Self::Logs),
            "drift" => Some(Self::Drift),
            "verification" => Some(Self::Verification),
            "datasets" => Some(Self::Datasets),
            "gateway" => Some(Self::Gateway),
            "storage" => Some(Self::Storage),
            "experiments" => Some(Self::Experiments),
            "rum" => Some(Self::Rum),
            "github" => Some(Self::Github),
            _ => None,
        }
    }

    /// Split a fully-qualified `"namespace.table"` FQN into `(Self, table_name)`.
    ///
    /// Returns `None` for names that are not a known Bifrost namespace prefix followed
    /// by a single-segment table (CTEs, aliases, three-part names, unknown namespaces).
    pub fn split_fqn(fqn: &str) -> Option<(Self, String)> {
        for ns in Self::ALL {
            let ns_str = ns.as_str();
            let prefix_len = ns_str.len();
            if fqn.len() > prefix_len + 1
                && fqn.starts_with(ns_str)
                && fqn.as_bytes()[prefix_len] == b'.'
            {
                let name = &fqn[prefix_len + 1..];
                if !name.is_empty() && !name.contains('.') {
                    return Some((ns, name.to_owned()));
                }
            }
        }
        None
    }

    /// # Panics
    /// Never panics — all variant strings are valid Iceberg namespace identifiers.
    pub fn to_namespace_ident(self) -> NamespaceIdent {
        NamespaceIdent::from_strs([self.as_str()]).expect("namespace identifier is always valid")
    }
}

impl std::fmt::Display for BifrostNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Joins a table binding's namespace and table into the canonical Wyrd FQN.
///
/// A wire `TenantTableBinding` carries its namespace either with the `bifrost.`
/// root (`bifrost.bifrost`) or with that root already stripped
/// (`oracle::tail_discovery::wire_binding`), so every consumer that has to name the
/// catalog's closed namespace set normalizes through this one function rather
/// than guessing which producer built the binding it holds.
pub(crate) fn canonical_table_name(namespace: &str, table: &str) -> String {
    if namespace.starts_with("bifrost.") {
        format!("{namespace}.{table}")
    } else {
        format!("bifrost.{namespace}.{table}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_domain_namespace_round_trips_all_known() {
        for ns in BifrostNamespace::ALL {
            let segment = ns
                .as_str()
                .split('.')
                .next_back()
                .expect("namespace has dot");
            assert_eq!(
                BifrostNamespace::from_domain_namespace(segment),
                Some(ns),
                "from_domain_namespace(\"{segment}\") must round-trip to {ns:?}"
            );
        }
    }

    #[test]
    fn from_domain_namespace_unknown_returns_none() {
        assert!(BifrostNamespace::from_domain_namespace("unknown_namespace").is_none());
    }

    /// Forge keeps its own namespace allowlist (in Rust and in the Postgres
    /// CHECKs on its task tables); a Bifrost namespace missing from it has
    /// every planning hint refused and is never maintained.
    ///
    /// # Panics
    /// Panics when Forge refuses a known Bifrost namespace.
    #[test]
    fn forge_accepts_every_bifrost_namespace() {
        for ns in BifrostNamespace::ALL {
            assert!(
                vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity::new(
                    crate::catalog::BIFROST_CATALOG_NAME,
                    ns.as_str(),
                    "events",
                )
                .is_ok(),
                "Forge refuses {ns:?}"
            );
        }
    }

    /// The `Datasets` namespace renders as `bifrost.datasets` and resolves back from
    /// both its wire spelling and its bare domain namespace.
    ///
    /// # Panics
    ///
    /// Panics when the rendered name or either lookup differs from `Datasets`.
    #[test]
    fn bifrost_namespace_datasets_variant_round_trips() {
        let datasets = BifrostNamespace::Datasets;
        assert_eq!(datasets.as_str(), "bifrost.datasets");
        assert_eq!(
            BifrostNamespace::from_wire("bifrost.datasets"),
            Some(datasets)
        );
        assert_eq!(
            BifrostNamespace::from_domain_namespace("datasets"),
            Some(datasets)
        );
    }
}
