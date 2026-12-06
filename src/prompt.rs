//! PuriPuly-compatible external translation prompt assembly.
//! Derived from PuriPuly Heart (AGPL-3.0-or-later); see assets/prompts/LICENSE-PuriPuly-Heart.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputChannel {
    SelfUser,
    Peer,
}

impl InputChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelfUser => "self",
            Self::Peer => "peer",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PeerRequestKind {
    #[default]
    Normal,
    Preview,
    Continuation,
}

pub struct PromptSet {
    generic: String,
    luna: String,
    target_rules: BTreeMap<String, String>,
    examples: BTreeMap<String, String>,
    peer_provisional: String,
    peer_continuation: String,
    uses_custom_resources: bool,
}

impl PromptSet {
    pub fn load(directory: &Path) -> io::Result<Self> {
        let luna_path = directory.join("translation_prompt_luna.md");
        Ok(Self {
            generic: read_required(&directory.join("translation_prompt.md"))?,
            luna: read_required(&luna_path)?,
            target_rules: read_markdown_files(&directory.join("prompt-rules/target-language"))?,
            examples: read_markdown_files(&directory.join("prompt-examples/language-pair"))?,
            peer_provisional: read_required(&directory.join("peer_provisional_instruction.md"))?,
            peer_continuation: read_required(&directory.join("peer_continuation_instruction.md"))?,
            uses_custom_resources: false,
        })
    }

    pub fn render(
        &self,
        source_name: &str,
        target_name: &str,
        channel: InputChannel,
        source_specified: bool,
        model: Option<&str>,
    ) -> io::Result<String> {
        self.render_kind(
            source_name,
            target_name,
            channel,
            source_specified,
            PeerRequestKind::Normal,
            model,
        )
    }

    pub fn render_kind(
        &self,
        source_name: &str,
        target_name: &str,
        channel: InputChannel,
        source_specified: bool,
        peer_kind: PeerRequestKind,
        model: Option<&str>,
    ) -> io::Result<String> {
        let template =
            if model.is_some_and(|model| model == "gpt-6-luna" || model.ends_with("/gpt-6-luna")) {
                &self.luna
            } else {
                &self.generic
            };
        let is_peer = channel == InputChannel::Peer;
        let is_preview = is_peer && peer_kind == PeerRequestKind::Preview;
        let is_continuation = is_peer && peer_kind == PeerRequestKind::Continuation;
        let channel = channel.as_str();
        let rules_key = target_rules_key(target_name);
        let rules = rules_key
            .and_then(|key| self.target_rules.get(key))
            .map_or("", String::as_str);
        let examples = if source_specified && self.uses_custom_resources {
            self.select_examples(source_name, target_name)
                .replace("${inputChannel}", channel)
        } else {
            String::new()
        };
        let variables = [
            (
                "${sourceLanguageSetting}",
                if source_specified {
                    source_name
                } else {
                    "Unspecified"
                },
            ),
            ("${targetName}", target_name),
            ("${inputChannel}", channel),
        ];
        let mut rendered = template.to_owned();
        for (key, value) in variables {
            rendered = rendered.replace(key, value);
        }
        rendered = rendered.replace(
            "${sourceName}",
            if source_specified {
                source_name
            } else {
                "<input>"
            },
        );
        let source_text_ref = if source_specified {
            format!("the {source_name} text")
        } else {
            "<input>".into()
        };
        rendered = rendered.replace("${sourceTextRef}", &source_text_ref);
        rendered = rendered.replace("${targetLanguageRules}", rules);
        rendered = rendered.replace("${translationExamples}", &examples);
        rendered = rendered.replace(
            "${targetLanguageRulesSection}",
            &optional_section("### Target language Rules", rules),
        );
        rendered = rendered.replace(
            "${translationExamplesSection}",
            &optional_section("## Examples", &examples),
        );
        rendered = render_conditional(
            rendered,
            "completeSourceOnly",
            !(is_preview || is_continuation),
        );
        rendered = rendered.replace(
            "${peerProvisionalSection}",
            if is_preview {
                self.peer_provisional.as_str()
            } else {
                ""
            },
        );
        rendered = rendered.replace(
            "${peerContinuationSection}",
            if is_continuation {
                self.peer_continuation.as_str()
            } else {
                ""
            },
        );
        let rendered = collapse_blank_lines(rendered);
        if rendered.contains("${") {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "translation prompt contains unresolved placeholders",
            ))
        } else {
            Ok(rendered)
        }
    }

    fn select_examples(&self, source_name: &str, target_name: &str) -> &str {
        let source = language_pair_key(source_name);
        let target = language_pair_key(target_name);
        let exact = format!("{source}-to-{target}");
        self.examples
            .get(&exact)
            .or_else(|| {
                (target == "english")
                    .then(|| self.examples.get("fallback"))
                    .flatten()
            })
            .map_or("", String::as_str)
    }
}

pub fn build_user_message(text: &str, context: &str, participants: Option<u32>) -> String {
    let mut input = String::new();
    if let Some(participants) = participants.filter(|count| *count >= 1) {
        input.push_str(&format!("<scene>\nPeople: {participants}\n</scene>\n\n"));
    }
    input.push_str(&format!("<input>\n{text}\n</input>"));
    if context.is_empty() {
        input
    } else {
        format!("<context>\n{context}\n</context>\n\n{input}")
    }
}

fn read_trimmed(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}

fn read_required(path: &Path) -> io::Result<String> {
    let text = read_trimmed(path)?;
    if text.is_empty() {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("required prompt resource is empty: {}", path.display()),
        ))
    } else {
        Ok(text)
    }
}

fn read_markdown_files(directory: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    if !directory.is_dir() {
        return Ok(files);
    }
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_file() && path.extension().is_some_and(|extension| extension == "md") {
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            files.insert(name, read_trimmed(&path)?);
        }
    }
    Ok(files)
}

fn normalize_language(value: &str) -> String {
    let mut normalized = value.trim().to_lowercase();
    for (old, new) in [("_", "-"), ("/", "-"), ("(", " "), (")", " ")] {
        normalized = normalized.replace(old, new);
    }
    normalized
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn language_pair_key(value: &str) -> String {
    let key = normalize_language(value);
    let tokens: Vec<&str> = key.split('-').collect();
    if [
        "chinese-simplified",
        "simplified-chinese",
        "zh-cn",
        "zh-hans",
        "zh-sg",
    ]
    .contains(&key.as_str())
    {
        return "chinese-simplified".into();
    }
    if [
        "chinese-traditional",
        "traditional-chinese",
        "zh-tw",
        "zh-hant",
        "zh-hk",
        "zh-mo",
    ]
    .contains(&key.as_str())
    {
        return "chinese-traditional".into();
    }
    if ["chinese", "zh", "mandarin"].contains(&key.as_str()) {
        return "chinese".into();
    }
    if tokens.contains(&"chinese") || tokens.contains(&"mandarin") || key.starts_with("zh-") {
        if tokens.iter().any(|token| {
            [
                "traditional",
                "hant",
                "tw",
                "taiwan",
                "hk",
                "hong-kong",
                "mo",
                "macau",
            ]
            .contains(token)
        }) {
            return "chinese-traditional".into();
        }
        if tokens
            .iter()
            .any(|token| ["simplified", "hans", "cn", "sg"].contains(token))
        {
            return "chinese-simplified".into();
        }
        return "chinese".into();
    }
    key
}

fn target_rules_key(value: &str) -> Option<&str> {
    match language_pair_key(value).as_str() {
        "english" => Some("english"),
        "japanese" => Some("japanese"),
        "korean" => Some("korean"),
        "chinese" | "chinese-simplified" | "chinese-traditional" => Some("chinese"),
        _ => None,
    }
}

fn optional_section(heading: &str, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        String::new()
    } else {
        format!("{heading}\n{body}\n\n")
    }
}

fn render_conditional(mut text: String, key: &str, keep: bool) -> String {
    let start = format!("${{{key}}}");
    let end_key = format!("{}{}", key[..1].to_uppercase(), &key[1..]);
    let end = format!("${{end{end_key}}}");
    while let Some(start_pos) = text.find(&start) {
        let body_start = start_pos + start.len();
        let Some(relative_end) = text[body_start..].find(&end) else {
            break;
        };
        let end_pos = body_start + relative_end;
        let replacement = if keep {
            text[body_start..end_pos].to_owned()
        } else {
            String::new()
        };
        text.replace_range(start_pos..end_pos + end.len(), &replacement);
    }
    text
}

fn collapse_blank_lines(mut text: String) -> String {
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn prompts() -> PromptSet {
        PromptSet::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
        )
        .unwrap()
    }

    #[test]
    fn current_puripuly_templates_render_without_placeholders() {
        let prompts = prompts();
        let generic = prompts
            .render("Korean", "English", InputChannel::SelfUser, true, None)
            .unwrap();
        let other = prompts
            .render("English", "Japanese", InputChannel::Peer, true, None)
            .unwrap();
        assert!(generic.starts_with("# Role: VRChat Social Interpreter"));
        assert!(generic.contains("Target: English"));
        assert!(generic.contains("Channel: self"));
        assert!(!generic.contains("${"));
        assert_eq!(
            generic.split("## Translation Settings").next(),
            other.split("## Translation Settings").next()
        );
        assert!(!generic.contains("## Examples"));
    }

    #[test]
    fn luna_and_unspecified_source_follow_puripuly_selection() {
        let prompts = prompts();
        let luna = prompts
            .render(
                "English",
                "French",
                InputChannel::Peer,
                true,
                Some("gpt-6-luna"),
            )
            .unwrap();
        assert!(luna.starts_with("# Role: VRChat Social Interpreter"));
        assert!(luna.contains("Target: French"));
        let unspecified = prompts
            .render("English", "French", InputChannel::Peer, false, None)
            .unwrap();
        assert!(unspecified.contains("Source: Unspecified"));
        assert!(!unspecified.contains("## Examples"));
    }

    #[test]
    fn unresolved_custom_placeholders_are_rejected() {
        let mut prompts = prompts();
        prompts.generic = "Translate ${sourceTextRef}: ${unknown}".into();
        assert!(
            prompts
                .render("English", "French", InputChannel::Peer, true, None)
                .is_err()
        );
    }

    #[test]
    fn peer_preview_and_continuation_use_upstream_api_sections() {
        let prompts = prompts();
        let preview = prompts
            .render_kind(
                "English",
                "Japanese",
                InputChannel::Peer,
                true,
                PeerRequestKind::Preview,
                None,
            )
            .unwrap();
        assert!(preview.contains("## Peer Provisional"));
        assert!(!preview.contains("## Complete-Turn Omissions"));
        assert!(!preview.contains("${"));
        let continuation = prompts
            .render_kind(
                "English",
                "Japanese",
                InputChannel::Peer,
                true,
                PeerRequestKind::Continuation,
                None,
            )
            .unwrap();
        assert!(continuation.contains("## Peer Continuation"));
        assert!(!continuation.contains("${"));
    }

    #[test]
    fn user_message_keeps_scene_context_and_input_separate() {
        assert_eq!(
            build_user_message("hello", "[self] earlier", Some(2)),
            "<context>\n[self] earlier\n</context>\n\n<scene>\nPeople: 2\n</scene>\n\n<input>\nhello\n</input>"
        );
        assert_eq!(
            build_user_message("hello", "", None),
            "<input>\nhello\n</input>"
        );
    }
}
