//! The SIL authoring guide, and its worked examples one at a time.
//!
//! `guide.md` holds both. Everything above its
//! `<!-- observation_examples` marker is the guide; each `### <name>` section below it is one worked
//! example. The version is derived from the guide's text, so it changes whenever the guide does.

use std::sync::OnceLock;

use ring::digest;
use serde::Serialize;

use super::encoding::{hex, python_repr, python_strip};

const GUIDE: &str = include_str!("guide.md");
const MARKER: &str = "<!-- observation_examples";
const VERSION_PREFIX: &str = "observation-guide-";

/// One worked example: its name, its first line (what it shows) and the whole section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Example {
    pub name: String,
    pub summary: String,
    pub text: String,
}

struct Parts {
    text: String,
    version: String,
    examples: Vec<Example>,
}

/// Whether a section name matches the hosted reader's `\w+`.
fn is_word(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn parts() -> &'static Parts {
    static PARTS: OnceLock<Parts> = OnceLock::new();
    PARTS.get_or_init(|| {
        let (core, rest) = GUIDE
            .split_once(MARKER)
            .expect("guide.md keeps its examples marker");
        let text = format!("{}\n", core.trim());
        let version = format!(
            "{VERSION_PREFIX}{}",
            &hex(digest::digest(&digest::SHA256, text.as_bytes()).as_ref())[..10]
        );
        // `^### (\w+)\n(.*?)(?=^### |\Z)` over what follows the marker's closing `-->`.
        let sections = rest.split_once("-->").map_or("", |(_, after)| after);
        let mut examples: Vec<Example> = Vec::new();
        let mut current: Option<(String, String)> = None;
        for line in sections.split_inclusive('\n') {
            let heading = line
                .strip_prefix("### ")
                .and_then(|name| name.strip_suffix('\n'))
                .filter(|name| is_word(name));
            match heading {
                Some(name) => {
                    if let Some((name, body)) = current.take() {
                        examples.push(example(name, &body));
                    }
                    current = Some((name.to_owned(), String::new()));
                }
                None => {
                    if let Some((_, body)) = current.as_mut() {
                        body.push_str(line);
                    }
                }
            }
        }
        if let Some((name, body)) = current.take() {
            examples.push(example(name, &body));
        }
        Parts {
            text,
            version,
            examples,
        }
    })
}

fn example(name: String, body: &str) -> Example {
    let body = body.trim();
    Example {
        summary: body.split('\n').next().unwrap_or("").to_owned(),
        text: body.to_owned(),
        name,
    }
}

/// The answer of `GET /observations/guide`: only the fields that are set are written.
#[derive(Debug, Clone, Serialize)]
pub struct GuideResponse {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examples: Option<Summaries>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Each example's name and summary, in the guide's order.
#[derive(Debug, Clone)]
pub struct Summaries(Vec<(String, String)>);

impl Serialize for Summaries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, summary) in &self.0 {
            map.serialize_entry(name, summary)?;
        }
        map.end()
    }
}

/// The guide, or the example `topic` names, or a refusal that lists the examples.
pub fn guide(topic: Option<&str>) -> GuideResponse {
    let parts = parts();
    let summaries = || {
        Summaries(
            parts
                .examples
                .iter()
                .map(|e| (e.name.clone(), e.summary.clone()))
                .collect(),
        )
    };
    let mut response = GuideResponse {
        version: parts.version.clone(),
        guide: None,
        examples: None,
        topic: None,
        text: None,
        error: None,
    };
    match topic.filter(|topic| !topic.is_empty()) {
        None => {
            response.guide = Some(parts.text.clone());
            response.examples = Some(summaries());
        }
        Some(topic) => match parts
            .examples
            .iter()
            .find(|e| e.name == python_strip(topic))
        {
            Some(chosen) => {
                response.topic = Some(chosen.name.clone());
                response.text = Some(chosen.text.clone());
            }
            None => {
                let names: Vec<&str> = parts.examples.iter().map(|e| e.name.as_str()).collect();
                response.error = Some(format!(
                    "Unknown topic {}. Choose one of: {}",
                    python_repr(topic),
                    names.join(", ")
                ));
                response.examples = Some(summaries());
            }
        },
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_and_its_examples_are_read_from_the_file() {
        let whole = guide(None);
        assert!(whole.version.starts_with(VERSION_PREFIX));
        assert_eq!(whole.version.len(), VERSION_PREFIX.len() + 10);
        assert!(!whole.guide.as_deref().unwrap().contains(MARKER));
        let names: Vec<String> = whole
            .examples
            .as_ref()
            .unwrap()
            .0
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(names.len(), 7);
        let one = guide(Some(&format!(" {} ", names[0])));
        assert_eq!(one.topic.as_deref(), Some(names[0].as_str()));
        assert!(one
            .text
            .as_deref()
            .unwrap()
            .starts_with(&parts().examples[0].summary));
        let unknown = guide(Some("nothing"));
        assert!(unknown
            .error
            .unwrap()
            .starts_with("Unknown topic 'nothing'. Choose one of: "));
    }
}
