//! tx-core plugin `inbox`: everything that needs the operator, one open item per agent.
//!
//! By default items come only from explicit `tx inbox post` calls (the `tx-inbox` skill); state-
//! derived items ([`sink`], summarised by [`last_reply`]) are opt-in via `settings.finished` and
//! `settings.waiting`. Items live in a locked JSON document ([`store`]); [`service`] holds the
//! operations every front end shares (the verbs in [`verbs`], the message viewer in [`ui`] +
//! [`run`]); [`bar`] is the status-line count. No desktop, sound or command notifications: the
//! operator opens the inbox.

pub mod artifacts;
pub mod bar;
pub mod focus;
pub mod last_reply;
pub mod run;
pub mod service;
pub mod settings;
pub mod sink;
pub mod store;
pub mod ui;
pub mod verbs;

use tx_core::{Plugin, PluginError, Registry};

pub const PLUGIN_ID: &str = "inbox";

#[derive(Clone, Copy, Debug, Default)]
pub struct InboxPlugin;

impl Plugin for InboxPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        let settings = settings::Settings::parse(registry.settings()).map_err(|reason| {
            PluginError::Register {
                plugin: PLUGIN_ID.to_owned(),
                reason,
            }
        })?;
        registry.sink(Box::new(sink::Sink::new(
            settings,
            registry.config().clone(),
        )));
        for verb in verbs::verbs() {
            registry.verb(verb);
        }
        Ok(())
    }
}
