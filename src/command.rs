//! A single entry point in the terminal, alongside Pi's /skill: commands.
use crate::child;
use pi_rs_core::{
    ContextContent, CustomMessage, ExtensionCommandAction as Action, ExtensionCommandEffects,
    ExtensionResult, ExtensionUserMessage,
};
use std::{io::Read, path::Path};

// The native editor's built-in slash list includes /skill:setup-pstack
// but omits executable commands. Otherwise Enter on /pstack selects setup.
pub fn complete(call: &pi_rs_core::AutocompleteCall) -> Option<pi_rs_core::AutocompleteReply> {
    let pi_rs_core::AutocompleteCall::GetSuggestions { draft, .. } = call else {
        return None;
    };
    let prefix = draft.text.trim_start();
    if draft.cursor != draft.text.len()
        || !prefix.starts_with("/pst")
        || !"/pstack".starts_with(prefix)
    {
        return None;
    }
    Some(pi_rs_core::AutocompleteReply::Suggestions {
        prefix: prefix.into(),
        items: vec![pi_rs_core::UiAutocompleteItem {
            value: "pstack".into(),
            label: Some("/pstack".into()),
            description: Some("Run a pstack skill or list installed skills".into()),
        }],
    })
}

pub fn pstack(args: &str) -> ExtensionResult<ExtensionCommandEffects> {
    let root = child::skills().ok_or(
        "Missing pstack skills. Set PSTACK_HOME to the directory containing skills/ and agents/.",
    )?;
    let mut names = Vec::new();
    for item in std::fs::read_dir(&root)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            && item.path().join("SKILL.md").is_file()
        {
            names.push(name);
        }
    }
    let args = args.trim();
    let action = if matches!(args, "" | "help" | "--help") {
        names.sort();
        Action::Message {
            message: CustomMessage {
                custom_type: "pstack".into(),
                content: ContextContent::Text(format!(
                    "/pstack <task>  ·  poteto-mode\n/pstack <skill> <task>  ·  e.g. /pstack tdd Fix the failing test\n\n{}",
                    names.join(", ")
                )),
                display: true,
                details: None,
            },
        }
    } else {
        let (word, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let (name, task) = if names.iter().any(|name| name == word) {
            (word, rest.trim_start())
        } else {
            ("poteto-mode", args)
        };
        if !names.iter().any(|n| n == name) {
            return Err(format!("pstack skill {name:?} is not installed"));
        }
        Action::SendUserMessage {
            message: ExtensionUserMessage {
                content: ContextContent::Text(invocation(&root, name, task)?),
                deliver_as: None,
            },
        }
    };
    Ok(ExtensionCommandEffects {
        state: None,
        actions: vec![action],
    })
}

// Command-generated user messages do not pass through Pi's slash-command
// expander. Emit the same skill envelope so the host can collapse it in UI.
fn invocation(root: &Path, name: &str, task: &str) -> ExtensionResult<String> {
    let dir = root.join(name);
    let location = dir.join("SKILL.md");
    let mut data = Vec::new();
    std::fs::File::open(&location)
        .and_then(|file| file.take(65537).read_to_end(&mut data))
        .map_err(|e| format!("Could not read {}: {e}", location.display()))?;
    if data.len() > 65536 {
        return Err(format!(
            "{} exceeds Pi's 64 KiB skill limit",
            location.display()
        ));
    }
    let text = String::from_utf8_lossy(&data)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let body = match text.strip_prefix("---\n") {
        Some(value) => {
            value
                .split_once("\n---")
                .ok_or("Missing end of pstack skill frontmatter")?
                .1
        }
        None => text.as_str(),
    };
    let mut prompt = format!(
        "<skill name=\"{name}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
        location.display(),
        dir.display(),
        body.trim()
    );
    if !task.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(task);
    }
    Ok(prompt)
}

#[cfg(test)]
mod tests {
    use super::complete;
    use pi_rs_core::{AutocompleteCall, AutocompleteDraft, AutocompleteReply};

    #[test]
    fn prefer_the_exact_command_to_setup_pstack_without_hiding_other_completions() {
        let suggest = |text: &str| {
            complete(&AutocompleteCall::GetSuggestions {
                draft: AutocompleteDraft {
                    text: text.into(),
                    cursor: text.len(),
                },
                force: false,
            })
        };
        for request in ["/pst", "/psta", "/pstack"] {
            let Some(AutocompleteReply::Suggestions { prefix, items }) = suggest(request) else {
                panic!("missing pstack suggestion");
            };
            assert_eq!(prefix, request);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].value, "pstack");
        }
        for other in [
            "/",
            "/p",
            "/plan",
            "/model",
            "/skill:setup-pstack",
            "/pstack tdd",
            "see /pstack",
        ] {
            assert!(suggest(other).is_none(), "{other}");
        }
    }
}
