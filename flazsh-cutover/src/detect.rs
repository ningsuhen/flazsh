//! Recognise the common zsh setups from the text of the user's startup files.
//! Detection only informs the report; the candidate never depends on it.

use std::{fs, path::Path};

/// Startup files read from the config directory, in load order.
pub const STARTUP_FILES: &[&str] = &[".zshenv", ".zprofile", ".zshrc"];

/// Plugin manifests read in addition to the startup files (antidote).
const PLUGIN_LISTS: &[&str] = &[".zsh_plugins.txt"];

/// Plugins whose job flazsh now does: history, autosuggestions, prompt git status.
pub const REPLACED_BY_FLAZSH: &[&str] = &[
    "zsh-autosuggestions",
    "zsh-history-substring-search",
    "history-substring-search",
    "zsh-histdb",
    "zsh-git-prompt",
    "git-prompt",
    "gitstatus",
];

const MANAGERS: &[(&str, &str)] = &[
    ("oh-my-zsh", "oh-my-zsh.sh"),
    ("zinit", "zinit"),
    ("antidote", "antidote"),
    ("zplug", "zplug"),
];

const PLUGINS: &[&str] = &[
    "zsh-autosuggestions",
    "zsh-syntax-highlighting",
    "zsh-history-substring-search",
    "zsh-histdb",
];

const PROMPTS: &[(&str, &[&str])] = &[
    ("powerlevel10k", &["powerlevel10k", "p10k"]),
    ("starship", &["starship init"]),
    ("pure", &["sindresorhus/pure", "prompt pure", "pure.zsh"]),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    /// Plugin managers or frameworks; empty means plugins are sourced by hand (or absent).
    pub managers: Vec<&'static str>,
    pub plugins: Vec<&'static str>,
    pub prompt: &'static str,
    /// Plugins in this setup that flazsh replaces (see `flazsh-retire`).
    pub replaceable: Vec<&'static str>,
}

pub fn detect(text: &str) -> Setup {
    let managers = MANAGERS
        .iter()
        .filter(|(_, marker)| text.contains(marker))
        .map(|(name, _)| *name)
        .collect();
    let plugins = PLUGINS
        .iter()
        .filter(|p| text.contains(*p))
        .copied()
        .collect();
    let prompt = PROMPTS
        .iter()
        .find(|(_, markers)| markers.iter().any(|m| text.contains(m)))
        .map_or("default", |(name, _)| name);
    let replaceable = REPLACED_BY_FLAZSH
        .iter()
        .filter(|p| text.contains(*p))
        .copied()
        .collect();
    Setup {
        managers,
        plugins,
        prompt,
        replaceable,
    }
}

/// The directory zsh reads its startup files from: `$ZDOTDIR`, else `$HOME`.
pub fn config_dir(home: &Path, zdotdir: Option<&Path>) -> std::path::PathBuf {
    match zdotdir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
        _ => home.to_owned(),
    }
}

/// Concatenated text of the startup files and plugin lists that exist in `dir`.
pub fn read_config(dir: &Path) -> String {
    STARTUP_FILES
        .iter()
        .chain(PLUGIN_LISTS)
        .filter_map(|name| fs::read_to_string(dir.join(name)).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Setup {
    pub fn summary(&self) -> String {
        let list = |items: &[&str]| {
            if items.is_empty() {
                "none".to_owned()
            } else {
                items.join(", ")
            }
        };
        format!(
            "setup: {}; plugins: {}; prompt: {}; replaced by flazsh: {}",
            if self.managers.is_empty() {
                "plain zshrc".to_owned()
            } else {
                list(&self.managers)
            },
            list(&self.plugins),
            self.prompt,
            list(&self.replaceable)
        )
    }
}
