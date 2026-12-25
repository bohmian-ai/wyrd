//! The named Card types other than Verifier, and the Service component and
//! verification binding values.

use std::path::Path;

use serde_json::Value;
use wyrd_spec::envelope::CardKind;

use super::{
    ArtifactFile, Body, Card, CardDefinition, CardRef, FieldValue, Verifier, canonical_object,
    card_methods, fields, selection,
};

/// Generate a named Card type: its struct, `new`, the shared Card methods,
/// and its conversions into a [`CardDefinition`] and a sibling reference.
macro_rules! card_kind {
    ($(#[$doc:meta])* $ty:ident => $kind:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq)]
        pub struct $ty {
            /// The Card under construction.
            card: Card,
        }

        impl $ty {
            #[doc = concat!("An empty ", stringify!($kind), " Card named `name` at `version`, or with no version for the server to select; nothing is validated until its graph is.")]
            pub fn new<'v>(name: impl Into<String>, version: impl Into<Option<&'v str>>) -> Self {
                Self {
                    card: Card::new(CardKind::$kind, name, version.into()),
                }
            }
        }

        card_methods!($ty);

        impl From<$ty> for CardDefinition {
            /// The same Card, keeping what it references.
            fn from(card: $ty) -> Self {
                Self(std::sync::Arc::new(card.card))
            }
        }

        impl From<$ty> for FieldValue {
            /// A sibling reference to the Card, declared in the same graph.
            fn from(card: $ty) -> Self {
                Self::from(CardDefinition::from(card))
            }
        }

        impl From<&$ty> for CardDefinition {
            /// A copy of the Card as it is now.
            fn from(card: &$ty) -> Self {
                Self::from(card.clone())
            }
        }

        impl From<$ty> for $crate::cards::Declarable<'_> {
            /// The authored Card and everything it references.
            fn from(card: $ty) -> Self {
                Self::Card(Box::new(card.into()))
            }
        }

        impl From<&$ty> for $crate::cards::Declarable<'_> {
            /// A copy of the authored Card as it is now.
            fn from(card: &$ty) -> Self {
                Self::Card(Box::new(card.into()))
            }
        }
    };
}

card_kind!(
    /// A Service Card: a running system, its components, and the Verifiers
    /// that check it.
    Service => Service
);

fields!(Service [card.spec] {
    one description: Value = "description";
    one service_type: Value = "service_type";
    list components, add_component: Component = "components";
    list verified_by, add_verified_by: Binding = "verified_by";
    list tables, add_table: Table = "tables";
    one entry_point: Value = "entry_point";
    map deployment, add_deployment: Value = "deployment";
    one runtime: Value = "runtime";
    map service_config, add_service_config: Value = "service_config";
    list credential_refs, add_credential_ref: Value = "credential_refs";
    one content_hash: Value = "content_hash";
    one lock_hash: Value = "lock_hash";
    map metadata, add_metadata: Value = "metadata";
});

card_kind!(
    /// An Agent Card: a prompt run through an execution route with tools.
    ///
    /// Its `prompt` takes a [`skald_prompt::Prompt`], such as one
    /// [`skald_prompt::openai_chat`] builds, held inline and registered by
    /// the server with the Agent, or a reference to a registered Prompt.
    Agent => Agent
);

fields!(Agent [card.spec] {
    one prompt: FieldValue = "prompt";
    one execution_route: FieldValue = "execution_route";
    list tool_names, add_tool_name: Value = "tool_names";
    list tool_sources, add_tool_source: FieldValue = "tool_sources";
    one run_config: FieldValue = "run_config";
    list verified_by, add_verified_by: Binding = "verified_by";
});

card_kind!(
    /// A Model Card: a trained model's interface, task, and signature. A
    /// heavy Card, its weights are registered before any graph that
    /// references it, so lineage names the exact model judged.
    Model => Model
);

fields!(Model [card.spec] {
    one interface: Value = "interface";
    one task_type: Value = "task_type";
    one signature: Value = "signature";
    one sample_input: Value = "sample_input";
    list card_refs, add_card_ref: FieldValue = "card_refs";
});

card_kind!(
    /// A Data Card: a dataset's interface, schema, splits, and target
    /// columns. A heavy Card, its bytes are registered before any graph
    /// that references it, so lineage names the exact data covered.
    Data => Data
);

fields!(Data [card.spec] {
    one interface: Value = "interface";
    one schema: Value = "schema";
    list card_refs, add_card_ref: FieldValue = "card_refs";
    map splits, add_split: FieldValue = "splits";
    list target_columns, add_target_column: Value = "target_columns";
    one sql: Value = "sql";
    one stats: Value = "stats";
});

card_kind!(
    /// An Experiment Card: the targets and parameters of a set of Runs. A
    /// heavy Card, it is registered before any graph that references it.
    Experiment => Experiment
);

fields!(Experiment [card.spec] {
    one experiment_type: Value = "experiment_type";
    one description: Value = "description";
    list target_refs, add_target_ref: FieldValue = "target_refs";
    map default_parameters, add_default_parameter: Value = "default_parameters";
    list card_refs, add_card_ref: FieldValue = "card_refs";
    map details, add_detail: Value = "details";
});

card_kind!(
    /// An Mcp Card: one external Streamable HTTP MCP connection.
    Mcp => Mcp
);

fields!(Mcp [card.spec] {
    one description: Value = "description";
    one transport: Value = "transport";
    one url: Value = "url";
    list scopes, add_scope: Value = "scopes";
    map details, add_detail: Value = "details";
});

card_kind!(
    /// An Artifact Card: a local file or directory published before the graph
    /// that references it, or an Artifact defined only by its spec, which is
    /// declared in its graph like any sibling Card.
    ///
    /// Declared or validated as a root, a local Artifact is its own sole
    /// publication.
    Artifact => Artifact
);

impl Artifact {
    /// The `file` Artifact named `name` at `version`, or with no version for
    /// the server to select, published from the file or directory at `path`
    /// before its graph; nothing is read until it is published.
    pub fn from_path<'v>(
        name: impl Into<String>,
        version: impl Into<Option<&'v str>>,
        path: impl AsRef<Path>,
    ) -> Self {
        let mut artifact = Self::new(name, version).artifact_kind("file");
        artifact.card.source = Some(path.as_ref().to_path_buf());
        artifact
    }

    /// Select the fixed file or directory prefix `path` of this Artifact,
    /// referenced as the Artifact itself is at any reference position: a
    /// sibling, which a local source's published reference replaces.
    pub fn file(&self, path: impl Into<String>) -> ArtifactFile {
        let reference = FieldValue::from(self.clone());
        ArtifactFile(FieldValue {
            value: selection(reference.value, path.into()),
            captures: reference.captures,
        })
    }
}

fields!(Artifact [card.spec] {
    one artifact_kind: Value = "artifact_kind";
    list artifact_uris, add_artifact_uri: Value = "artifact_uris";
    one content_type: Value = "content_type";
    one size_bytes: Value = "size_bytes";
    one integrity: Value = "integrity";
    one schema_ref: FieldValue = "schema_ref";
    one framework_adapter: Value = "framework_adapter";
    one external_uri: Value = "external_uri";
    map metadata, add_metadata: Value = "metadata";
});

/// One Service component: an alias for a referenced Card and the Verifiers
/// that check it.
#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    /// The component's fields.
    body: Body,
}

impl Component {
    /// The component `alias` for `reference`: a Card, an exact [`CardRef`],
    /// or a YAML reference path; nothing is validated until its graph is.
    pub fn new(alias: impl Into<String>, reference: impl Into<FieldValue>) -> Self {
        Self {
            body: Body::new([
                ("alias", FieldValue::from(alias.into())),
                ("ref", reference.into()),
            ]),
        }
    }
}

fields!(Component [body] {
    list verified_by, add_verified_by: Binding = "verified_by";
    one source: Value = "source";
    map config, add_config: Value = "config";
    list credential_refs, add_credential_ref: Value = "credential_refs";
});

canonical_object!(Component, Binding);

impl From<Component> for FieldValue {
    /// The canonical component object.
    fn from(component: Component) -> Self {
        component.body.into_field()
    }
}

/// One Bifrost dataset table a Service declares: its name inside
/// `bifrost.datasets` and the JSON Schema whose `properties` order is the
/// table's column order. Declaration creates the table, or refuses one that
/// exists with different columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    /// The table's fields.
    body: Body,
}

impl Table {
    /// The table `name` with the JSON Schema object `schema`; nothing is
    /// validated until its graph is.
    pub fn new(name: impl Into<String>, schema: Value) -> Self {
        Self {
            body: Body::new([
                ("name", FieldValue::from(name.into())),
                ("schema", FieldValue::from(schema)),
            ]),
        }
    }
}

canonical_object!(Table);

impl From<Table> for FieldValue {
    /// The canonical table object.
    fn from(table: Table) -> Self {
        table.body.into_field()
    }
}

/// When a binding's Verifier runs, authored inline on its `runs_on`.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    /// The activation's fields.
    body: Body,
}

impl Trigger {
    /// An activation of `kind`.
    fn of(kind: &str) -> Self {
        Self {
            body: Body::new([("kind", FieldValue::from(kind))]),
        }
    }

    /// Run on each occurrence of the five-field `cron` expression, in UTC
    /// unless [`Trigger::tz`] names a zone.
    pub fn schedule(cron: impl Into<String>) -> Self {
        let mut trigger = Self::of("schedule");
        trigger.body.set("cron", FieldValue::from(cron.into()));
        trigger
    }

    /// Run once per group, the duration `after`, such as `30m`, past its
    /// latest acknowledged evidence.
    pub fn group_end(after: impl Into<String>) -> Self {
        let mut trigger = Self::of("group_end");
        trigger.body.set("after", FieldValue::from(after.into()));
        trigger
    }

    /// Run on each eligible pull request event of the owning Repository.
    #[must_use]
    pub fn pull_request() -> Self {
        Self::of("pull_request")
    }
}

fields!(Trigger [body] {
    one description: Value = "description";
    one tz: Value = "tz";
});

impl From<Trigger> for FieldValue {
    /// The canonical activation object.
    fn from(trigger: Trigger) -> Self {
        trigger.body.into_field()
    }
}

/// What a binding does when its Verifier fails or a group changes verdict,
/// authored inline on `on_failure` or `on_verdict_change`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reaction {
    /// The reaction's fields.
    body: Body,
}

impl Reaction {
    /// Send through the workspace notification destination `name`, with its
    /// default message unless [`Reaction::message`] sets one.
    pub fn destination(name: impl Into<String>) -> Self {
        Self {
            body: Body::new([
                ("kind", FieldValue::from("destination")),
                ("destination", FieldValue::from(name.into())),
            ]),
        }
    }

    /// Send an HTTP request to `url` with `method`, such as `post`. A `url`
    /// beginning with `/` is sent to the origin of the connection
    /// [`Reaction::auth`] names.
    pub fn http(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            body: Body::new([
                ("kind", FieldValue::from("http")),
                ("method", FieldValue::from(method.into())),
                ("url", FieldValue::from(url.into())),
            ]),
        }
    }
}

fields!(Reaction [body] {
    one message: Value = "message";
    one description: Value = "description";
    map headers, add_header: Value = "headers";
    one body: Value = "body";
    one auth: Value = "auth";
    one timeout_seconds: Value = "timeout_seconds";
    one expect_status: Value = "expect_status";
    one budget: Value = "budget";
});

canonical_object!(Trigger, Reaction);

impl From<Reaction> for FieldValue {
    /// The canonical reaction object.
    fn from(reaction: Reaction) -> Self {
        reaction.body.into_field()
    }
}

/// One verification binding: the Verifier to run, when it runs, and the
/// reactions to its verdicts.
#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    /// The binding's fields.
    body: Body,
}

impl Binding {
    /// Bind `verifier`: a [`Verifier`], an exact [`CardRef`], or a YAML
    /// reference path.
    pub fn new(verifier: impl Into<FieldValue>) -> Self {
        Self {
            body: Body::new([("verifier", verifier.into())]),
        }
    }
}

fields!(Binding [body] {
    one runs_on: Trigger = "runs_on";
    list on_failure, add_on_failure: Reaction = "on_failure";
    list on_verdict_change, add_on_verdict_change: Reaction = "on_verdict_change";
});

impl From<Verifier> for Binding {
    /// Bind the Verifier with no activation or reactions.
    fn from(verifier: Verifier) -> Self {
        Self::new(verifier)
    }
}

impl From<CardRef> for Binding {
    /// Bind the registered Verifier with no activation or reactions.
    fn from(verifier: CardRef) -> Self {
        Self::new(verifier)
    }
}

impl From<&str> for Binding {
    /// Bind the Verifier at the YAML reference path.
    fn from(verifier: &str) -> Self {
        Self::new(verifier)
    }
}

impl From<Binding> for FieldValue {
    /// The canonical binding object.
    fn from(binding: Binding) -> Self {
        binding.body.into_field()
    }
}
