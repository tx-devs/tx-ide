//! The tx artifacts an item points at: its own `artifact`, and the ids its summary mentions that
//! exist in the artifact store (`<data>/plugins/artifacts/<uuid>/`, beside `<uuid>.json` holding
//! the title). [`ArtifactIndex::load`] lists the store's ids (one directory read, on refresh, never
//! per frame); titles are read only for the ids an item points at, and cached by the caller.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::store::Item;

/// The data directory the artifacts plugin keeps its store in.
pub const ARTIFACTS_PLUGIN: &str = "artifacts";
/// The short id shown for an artifact: its first 8 hex digits.
const SHORT_ID: usize = 8;

/// An artifact an item points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactRef {
    pub id: String,
    pub title: Option<String>,
}

impl ArtifactRef {
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(SHORT_ID)]
    }

    /// `📎 artifact <short-id> (<title>)`.
    pub fn badge(&self) -> String {
        match &self.title {
            Some(title) => format!("📎 artifact {} ({title})", self.short_id()),
            None => format!("📎 artifact {}", self.short_id()),
        }
    }
}

/// The ids in the artifact store, sorted.
#[derive(Clone, Debug, Default)]
pub struct ArtifactIndex {
    directory: PathBuf,
    ids: Vec<String>,
}

fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|character| character.is_ascii_hexdigit())
}

/// `8-4-4-4-12` hex groups.
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, length)| group.len() == length && is_hex(group))
}

impl ArtifactIndex {
    /// The store's ids; none when it does not exist yet.
    pub fn load(directory: &Path) -> Self {
        let mut ids: Vec<String> = std::fs::read_dir(directory)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| is_uuid(name))
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        Self {
            directory: directory.to_owned(),
            ids,
        }
    }

    /// The full id a token names: the same UUID, or the one id an 8-hex prefix begins.
    pub fn resolve(&self, token: &str) -> Option<&str> {
        let token = token.to_ascii_lowercase();
        if is_uuid(&token) {
            return self
                .ids
                .binary_search(&token)
                .ok()
                .map(|index| self.ids[index].as_str());
        }
        if token.len() != SHORT_ID || !is_hex(&token) {
            return None;
        }
        let start = self.ids.partition_point(|id| id.as_str() < token.as_str());
        let mut matches = self.ids[start..]
            .iter()
            .take_while(|id| id.starts_with(&token));
        let first = matches.next()?;
        matches.next().is_none().then_some(first.as_str())
    }

    /// The artifact's title from its `<id>.json`.
    pub fn title(&self, id: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.directory.join(format!("{id}.json"))).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        value["title"]
            .as_str()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
    }

    /// The artifacts `item` points at, its own first, each once; titles from `titles`, read
    /// into it when missing.
    pub fn refs(
        &self,
        item: &Item,
        titles: &mut BTreeMap<String, Option<String>>,
    ) -> Vec<ArtifactRef> {
        let tokens = item.attachments().into_iter().chain(
            item.summary
                .split(|character: char| !(character.is_ascii_hexdigit() || character == '-'))
                .filter(|token| !token.is_empty()),
        );
        let mut refs: Vec<ArtifactRef> = Vec::new();
        for token in tokens {
            let Some(id) = self.resolve(token) else {
                continue;
            };
            if refs.iter().any(|known| known.id == id) {
                continue;
            }
            let title = titles
                .entry(id.to_owned())
                .or_insert_with(|| self.title(id))
                .clone();
            refs.push(ArtifactRef {
                id: id.to_owned(),
                title,
            });
        }
        refs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Inbox, Kind, Post, Priority, Source};

    const PLAN: &str = "0036d582-f45b-456f-99da-f8ac859e7d17";
    const DIFF: &str = "5f58ae68-0000-4000-8000-000000000001";
    const TWIN_A: &str = "abcdef12-0000-4000-8000-000000000001";
    const TWIN_B: &str = "abcdef12-0000-4000-8000-000000000002";

    /// A store of its own per test: the tests run in parallel.
    fn store(test: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tx-inbox-artifacts-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        for id in [PLAN, DIFF, TWIN_A, TWIN_B] {
            std::fs::create_dir_all(directory.join(id)).unwrap();
        }
        std::fs::write(
            directory.join(format!("{PLAN}.json")),
            r#"{"id": "0036d582-f45b-456f-99da-f8ac859e7d17", "title": "PR 3 plan"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(directory.join("not-an-artifact")).unwrap();
        directory
    }

    fn item(summary: &str, artifact: Option<&str>) -> Item {
        let mut inbox = Inbox::default();
        let id = inbox.upsert(
            Post {
                agent: "alpha".to_owned(),
                agent_id: None,
                kind: Kind::Done,
                summary: summary.to_owned(),
                title: None,
                prompt: None,

                artifacts: artifact.map(str::to_owned).into_iter().collect(),
                priority: Priority::Normal,
                meta: None,
                source: Source::Post,
            },
            1.0,
        );
        let index = inbox.find(&id).unwrap();
        inbox.items[index].clone()
    }

    #[test]
    fn ids_resolve_by_uuid_or_unique_short_prefix_only() {
        let directory = store("resolve");
        let index = ArtifactIndex::load(&directory);
        assert_eq!(index.resolve(PLAN), Some(PLAN));
        assert_eq!(
            index.resolve("0036D582"),
            Some(PLAN),
            "case does not matter"
        );
        assert_eq!(
            index.resolve("abcdef12"),
            None,
            "two artifacts begin so: ambiguous"
        );
        assert_eq!(index.resolve("deadbeef"), None, "not in the store");
        assert_eq!(index.resolve("0036d58"), None, "too short");
        assert_eq!(
            ArtifactIndex::load(&directory.join("missing")).resolve(PLAN),
            None
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn an_items_artifacts_are_its_own_then_the_ones_it_mentions_with_titles() {
        let directory = store("refs");
        let index = ArtifactIndex::load(&directory);
        let mut titles = BTreeMap::new();
        let refs = index.refs(
            &item(
                "Plan in artifact 0036d582 (see 0036d582 again); diff 5f58ae68. Commit deadbeef.",
                Some(DIFF),
            ),
            &mut titles,
        );
        assert_eq!(
            refs,
            [
                ArtifactRef {
                    id: DIFF.to_owned(),
                    title: None
                },
                ArtifactRef {
                    id: PLAN.to_owned(),
                    title: Some("PR 3 plan".to_owned())
                },
            ]
        );
        assert_eq!(refs[1].badge(), "📎 artifact 0036d582 (PR 3 plan)");
        assert_eq!(refs[0].badge(), "📎 artifact 5f58ae68");
        assert_eq!(titles.len(), 2, "titles cached");
        assert!(
            index
                .refs(&item("nothing here", None), &mut titles)
                .is_empty()
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
