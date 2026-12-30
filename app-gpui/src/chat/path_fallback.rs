//! Path fallback for files that can't be attached to a message.
//!
//! Images over [`attachments::MAX_IMAGE_BYTES`], and dropped or picked files of a type the
//! composer can't attach (not an image, document or audio file, or a folder), are referenced by
//! path in the draft instead: `@rel/path` when inside the chat's working folder, the absolute
//! path when inside one of the project's other folders. That only happens when the agent can
//! actually read the path (inside a project folder and not hidden by the project's hidden
//! paths); otherwise the file is refused with a short reason, as before.

use std::path::Path;

use super::*;

/// Why a path can't be attached directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unattachable {
    TooLarge,
    Unsupported,
}

/// Classifies one path for the image attach flow. `None` means "attach it as usual".
pub(super) fn classify(is_image: bool, is_file: bool, len: u64) -> Option<Unattachable> {
    if is_image && is_file {
        (len > attachments::MAX_IMAGE_BYTES as u64).then_some(Unattachable::TooLarge)
    } else {
        // Other types, folders, and folders named like images (`shots.png/`).
        Some(Unattachable::Unsupported)
    }
}

/// The draft reference for `path` (all paths canonical), or `None` when the agent can't read it.
/// Inside `workspace_root` → `@rel/path`; inside another project folder → the absolute path.
/// Paths with whitespace are wrapped in backticks so they stay one token.
pub(super) fn reference_token(path: &Path, workspace_root: &Path, other_roots: &[PathBuf]) -> Option<String> {
    let wrap = |s: String| {
        if s.contains(char::is_whitespace) {
            format!("`{s}`")
        } else {
            s
        }
    };
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        let rel = rel.to_string_lossy().replace('\\', "/");
        let rel = if rel.is_empty() { ".".to_string() } else { rel };
        return Some(if rel.contains(char::is_whitespace) {
            wrap(rel)
        } else {
            format!("@{rel}")
        });
    }
    other_roots
        .iter()
        .any(|root| path.starts_with(root))
        .then(|| wrap(path.display().to_string()))
}

/// Appends `token` to the draft as its own word, followed by a space.
pub(super) fn append_reference(draft: &str, token: &str) -> String {
    if draft.is_empty() || draft.ends_with(char::is_whitespace) {
        format!("{draft}{token} ")
    } else {
        format!("{draft} {token} ")
    }
}

/// Whether the chat accepts a drop of these external paths (unsupported types are referenced by
/// path or refused with a reason instead of being silently ignored).
pub(super) fn accepts_external_drop(paths: &[PathBuf]) -> bool {
    !paths.is_empty()
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn refusal(kind: Unattachable, name: &str, why: &str) -> String {
    match kind {
        Unattachable::TooLarge => format!(
            "{name} is too large to attach (max {} MB) and {why}",
            attachments::MAX_IMAGE_BYTES / (1024 * 1024)
        ),
        Unattachable::Unsupported => format!("{name} can't be attached and {why}"),
    }
}

impl ChatWindow {
    /// Splits `paths` for the image attach flow: returns the paths to attach normally plus
    /// refusal messages. Unattachable paths the agent can read are added to the draft by path
    /// (with a toast saying why).
    pub(super) fn divert_unattachable_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<PathBuf>, Vec<String>) {
        let mut keep = Vec::new();
        let mut diverted: Vec<(PathBuf, Unattachable)> = Vec::new();
        for path in paths {
            // Unreadable metadata: leave it to the normal flow, which reports the error.
            let Ok(meta) = std::fs::metadata(path) else {
                keep.push(path.clone());
                continue;
            };
            match classify(attachments::is_supported_image_path(path), meta.is_file(), meta.len()) {
                None => keep.push(path.clone()),
                Some(kind) => diverted.push((path.clone(), kind)),
            }
        }
        if diverted.is_empty() {
            return (keep, Vec::new());
        }

        let mut refusals = Vec::new();
        let roots = self.project_root().and_then(|root| {
            let canon_root = std::fs::canonicalize(&root).ok()?;
            let project = self.active_project()?;
            let other_roots: Vec<PathBuf> = project
                .related()
                .iter()
                .filter_map(|f| std::fs::canonicalize(&f.path).ok())
                .collect();
            let mut hidden = superviser_backend::agent::load_project_entropy_config(&canon_root)
                .config
                .permissions
                .hidden_paths;
            for rule in project.hidden_paths {
                if !hidden.contains(&rule) {
                    hidden.push(rule);
                }
            }
            Some((canon_root, other_roots, hidden))
        });
        let mut tokens: Vec<(String, String, Unattachable)> = Vec::new();
        for (path, kind) in diverted {
            let name = display_name(&path);
            let Some((root, others, hidden)) = roots.as_ref() else {
                refusals.push(refusal(
                    kind,
                    &name,
                    "no project is open, so the agent can't read it by path.",
                ));
                continue;
            };
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let mut all_roots = vec![root.clone()];
            all_roots.extend(others.iter().cloned());
            if superviser_core::project::matching_path_rule_for_roots(&canon, &all_roots, hidden).is_some() {
                refusals.push(refusal(
                    kind,
                    &name,
                    "this project hides that path from the agent.",
                ));
                continue;
            }
            match reference_token(&canon, root, others) {
                Some(token) => tokens.push((token, name, kind)),
                None => refusals.push(refusal(
                    kind,
                    &name,
                    "it's outside this project's folders, so the agent can't read it. Move it into the project or add its folder in project settings.",
                )),
            }
        }

        if !tokens.is_empty() {
            let mut draft = self.composer.read(cx).value().to_string();
            for (token, _, _) in &tokens {
                draft = append_reference(&draft, token);
            }
            self.composer.update(cx, |s, cx| s.set_value(draft, window, cx));
            let msg = match tokens.as_slice() {
                [(_, name, Unattachable::TooLarge)] => format!(
                    "{name} is over the {} MB attachment limit, so its path was added to your message instead.",
                    attachments::MAX_IMAGE_BYTES / (1024 * 1024)
                ),
                [(_, name, Unattachable::Unsupported)] => {
                    format!("{name} can't be attached, so its path was added to your message instead.")
                }
                many => format!(
                    "Added paths for {} files that can't be attached (too large or unsupported type).",
                    many.len()
                ),
            };
            self.show_toast(msg, None, cx);
            self.focus_composer(window, cx);
        }
        (keep, refusals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_size_and_type() {
        let limit = attachments::MAX_IMAGE_BYTES as u64;
        assert_eq!(classify(true, true, limit), None);
        assert_eq!(classify(true, true, limit + 1), Some(Unattachable::TooLarge));
        assert_eq!(classify(false, true, 10), Some(Unattachable::Unsupported));
        assert_eq!(classify(false, false, 0), Some(Unattachable::Unsupported));
        assert_eq!(classify(true, false, 0), Some(Unattachable::Unsupported));
    }

    #[test]
    fn references_project_paths_relatively_and_other_folders_absolutely() {
        let root = Path::new("/work/app");
        let others = vec![PathBuf::from("/data/shared")];
        assert_eq!(
            reference_token(Path::new("/work/app/assets/huge.png"), root, &others).as_deref(),
            Some("@assets/huge.png")
        );
        assert_eq!(
            reference_token(Path::new("/work/app/my shots/a b.png"), root, &others).as_deref(),
            Some("`my shots/a b.png`")
        );
        assert_eq!(
            reference_token(Path::new("/data/shared/video.mov"), root, &others).as_deref(),
            Some("/data/shared/video.mov")
        );
        assert_eq!(reference_token(Path::new("/work/app"), root, &others).as_deref(), Some("@."));
        // Outside every project folder (including look-alike prefixes): the agent can't read it.
        assert_eq!(reference_token(Path::new("/Users/me/Desktop/x.zip"), root, &others), None);
        assert_eq!(reference_token(Path::new("/work/app2/x.zip"), root, &others), None);
    }

    #[test]
    fn appends_reference_as_own_word() {
        assert_eq!(append_reference("", "@a.png"), "@a.png ");
        assert_eq!(append_reference("look at", "@a.png"), "look at @a.png ");
        assert_eq!(append_reference("look at ", "@a.png"), "look at @a.png ");
        assert_eq!(append_reference("line\n", "@a.png"), "line\n@a.png ");
    }
}
