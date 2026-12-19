//! Claude Code takes images as blocks of the message, but any other attached file only by
//! its path. Those paths go at the end of the prompt text, and a saved prompt is read back
//! the same way, so a chat's own history shows the prompt and its files as they were sent.
use serde_json::Value;

const ATTACHED_FILES_HEADING: &str = "\n\nAttached file paths:\n";

/// The prompt text Claude gets: the words, then the path of each file that is no image.
pub fn with_attached_file_paths(text: &str, files: &[String]) -> String {
    if files.is_empty() {
        return text.to_string();
    }
    let list: Vec<String> = files.iter().map(|f| format!("- {}", Value::String(f.clone()))).collect();
    format!("{text}{ATTACHED_FILES_HEADING}{}", list.join("\n"))
}

/// A saved prompt apart: what the user wrote, and the files that went by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedPromptParts {
    pub text: String,
    pub files: Vec<String>,
}

fn is_absolute(file: &str) -> bool {
    file.starts_with('/') || egoista_proc::platform::win32::is_absolute(file)
}

/// The words and the file paths of a saved prompt. Text that does not end in exactly the
/// list [`with_attached_file_paths`] writes is returned whole.
pub fn split_attached_file_paths(text: &str) -> SavedPromptParts {
    let whole = || SavedPromptParts { text: text.to_string(), files: Vec::new() };
    let Some(at) = text.rfind(ATTACHED_FILES_HEADING) else {
        return whole();
    };
    let mut files = Vec::new();
    for line in text[at + ATTACHED_FILES_HEADING.len()..].trim_end_matches('\n').split('\n') {
        let Some(json) = line.strip_prefix("- ") else {
            return whole();
        };
        match serde_json::from_str::<Value>(json) {
            Ok(Value::String(file)) if is_absolute(&file) => files.push(file),
            _ => return whole(),
        }
    }
    SavedPromptParts { text: text[..at].to_string(), files }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_the_files_a_prompt_was_sent_with() {
        let files = vec!["/work/notes.md".to_string(), "C:\\work\\plan.txt".to_string()];
        let parts = split_attached_file_paths(&with_attached_file_paths("Look at these", &files));
        assert_eq!(parts, SavedPromptParts { text: "Look at these".into(), files });
    }

    #[test]
    fn leaves_the_users_own_text_whole_when_it_only_looks_like_the_list() {
        let text = "Use this exact sample in the README:\n\nAttached file paths:\n- \"docs/example.md\"";
        assert_eq!(split_attached_file_paths(text), SavedPromptParts { text: text.into(), files: vec![] });
    }
}
