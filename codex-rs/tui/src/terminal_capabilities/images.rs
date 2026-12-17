//! Detects image protocols and placement support, including fullscreen-only virtual placements.
use crate::tui::fullscreen_virtual_image_base;
use codex_terminal_detection::Multiplexer;
use codex_terminal_detection::TerminalInfo;
use codex_terminal_detection::TerminalName;
use codex_terminal_detection::terminal_info;
use std::env;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FullscreenGraphics {
    Inline,
    Kitty,
    Quadrants,
    QuadrantsWithDarkGaps,
}

/// Full-frame replacements require a direct connection to the terminal.
pub(crate) fn fullscreen_graphics() -> FullscreenGraphics {
    match super::direct_terminal_name() {
        Some(TerminalName::Iterm2) => FullscreenGraphics::Inline,
        Some(TerminalName::Kitty | TerminalName::Ghostty | TerminalName::Rex) => {
            FullscreenGraphics::Kitty
        }
        Some(TerminalName::AppleTerminal) => FullscreenGraphics::QuadrantsWithDarkGaps,
        _ => FullscreenGraphics::Quadrants,
    }
}

/// Some implementations discard pixel data when the placement is removed.
pub(crate) fn retains_image_data() -> bool {
    terminal_info().name != TerminalName::Iterm2
}

impl ImageProtocol {
    /// File-backed placements and Sixel pixels can scroll with inserted history.
    pub(crate) fn survives_history_insertion(self) -> bool {
        self == Self::Kitty
    }
}

const ITERM2_KITTY_MIN_VERSION: (u64, u64, u64) = (3, 6, 0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    KittyLocalFile,
    Sixel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PetImageSupport {
    Supported(ImageProtocol),
    Unsupported(PetImageUnsupportedReason),
}

impl PetImageSupport {
    pub(crate) fn protocol(self) -> Option<ImageProtocol> {
        match self {
            Self::Supported(protocol) => Some(protocol),
            Self::Unsupported(PetImageUnsupportedReason::RequiresVirtualPlacement) => {
                fullscreen_virtual_image_base().map(|_| ImageProtocol::Kitty)
            }
            Self::Unsupported(_) => None,
        }
    }

    pub(crate) fn unsupported_message(self) -> Option<&'static str> {
        match self {
            Self::Supported(_) => None,
            Self::Unsupported(reason) => self.protocol().is_none().then(|| reason.message()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PetImageUnsupportedReason {
    RequiresVirtualPlacement,
    UnsafePanePlacement,
    UpgradeRequired,
    Terminal,
}

impl PetImageUnsupportedReason {
    fn message(self) -> &'static str {
        match self {
            Self::RequiresVirtualPlacement => {
                "Pets are unavailable in this tmux pane. Use fullscreen Codex with allow-passthrough all, or run Codex outside tmux."
            }
            Self::UnsafePanePlacement => {
                "Pets are disabled in Zellij. Terminal images don’t stay reliably pane-local in Zellij. Run Codex outside Zellij to use pets."
            }
            Self::UpgradeRequired => {
                "Pets require iTerm2 3.6 or newer. Upgrade iTerm2 to use terminal pets."
            }
            Self::Terminal => {
                "Pets aren’t available in this terminal. Terminal pets need image support, and this terminal environment doesn’t expose a supported image protocol. Try a terminal with Kitty graphics or Sixel support, or run Codex outside tmux."
            }
        }
    }
}

pub(crate) fn detect_pet_image_support() -> PetImageSupport {
    if super::is_tmux_session() {
        return PetImageSupport::Unsupported(PetImageUnsupportedReason::RequiresVirtualPlacement);
    }

    if super::zellij_session() {
        return PetImageSupport::Unsupported(PetImageUnsupportedReason::UnsafePanePlacement);
    }

    image_support_for_terminal_environment(&terminal_info())
}

pub(crate) fn wrap_graphics_command(command: &str) -> String {
    if !super::tmux_transport() {
        return command.to_string();
    }

    super::escaped_dcs(command)
}

fn image_support_for_terminal_environment(info: &TerminalInfo) -> PetImageSupport {
    if info.name == TerminalName::Orca {
        return if supports_orca_kitty_graphics(
            info,
            env::var("ORCA_IMAGE_PROTOCOL").ok().as_deref(),
            env::var("TERM").ok().as_deref(),
            /*sty_present*/ super::screen_active(),
        ) {
            PetImageSupport::Supported(ImageProtocol::Kitty)
        } else {
            PetImageSupport::Unsupported(PetImageUnsupportedReason::Terminal)
        };
    }

    if env::var_os("KITTY_WINDOW_ID").is_some() {
        return PetImageSupport::Supported(ImageProtocol::Kitty);
    }

    if env::var_os("WEZTERM_EXECUTABLE").is_some() || env::var_os("WEZTERM_VERSION").is_some() {
        return PetImageSupport::Supported(ImageProtocol::Kitty);
    }

    pet_image_support_for_terminal(info)
}

fn supports_orca_kitty_graphics(
    info: &TerminalInfo,
    protocol: Option<&str>,
    term: Option<&str>,
    sty_present: bool,
) -> bool {
    info.multiplexer.is_none()
        && protocol == Some("kitty")
        && !sty_present
        && !term.is_some_and(|term| {
            term == "dumb" || term.starts_with("screen") || term.starts_with("tmux")
        })
}

fn pet_image_support_for_terminal(info: &TerminalInfo) -> PetImageSupport {
    match info.multiplexer {
        Some(Multiplexer::Tmux { .. }) => {
            return PetImageSupport::Unsupported(
                PetImageUnsupportedReason::RequiresVirtualPlacement,
            );
        }
        Some(Multiplexer::Zellij { .. }) => {
            return PetImageSupport::Unsupported(PetImageUnsupportedReason::UnsafePanePlacement);
        }
        None => {}
    }

    if supports_iterm2_kitty_graphics(info) {
        return PetImageSupport::Supported(ImageProtocol::KittyLocalFile);
    }

    if is_iterm2_terminal(info) {
        return PetImageSupport::Unsupported(PetImageUnsupportedReason::UpgradeRequired);
    }

    if supports_kitty_graphics(info) {
        return PetImageSupport::Supported(ImageProtocol::Kitty);
    }

    if supports_sixel(info) {
        return PetImageSupport::Supported(ImageProtocol::Sixel);
    }

    PetImageSupport::Unsupported(PetImageUnsupportedReason::Terminal)
}

fn supports_iterm2_kitty_graphics(info: &TerminalInfo) -> bool {
    is_iterm2_terminal(info)
        && version_prefix_is_at_least(
            info.version.as_deref(),
            /*minimum*/ ITERM2_KITTY_MIN_VERSION,
        )
}

fn is_iterm2_terminal(info: &TerminalInfo) -> bool {
    matches!(info.name, TerminalName::Iterm2)
        || terminal_field_contains(info.term_program.as_deref(), "iterm")
}

fn supports_kitty_graphics(info: &TerminalInfo) -> bool {
    matches!(
        info.name,
        TerminalName::Ghostty | TerminalName::Kitty | TerminalName::Rex | TerminalName::WezTerm
    ) || terminal_field_contains(info.term.as_deref(), "kitty")
        || terminal_field_contains(info.term.as_deref(), "ghostty")
        || terminal_field_contains(info.term.as_deref(), "wezterm")
        || terminal_field_contains(info.term_program.as_deref(), "kitty")
        || terminal_field_contains(info.term_program.as_deref(), "ghostty")
        || terminal_field_contains(info.term_program.as_deref(), "wezterm")
}

fn supports_sixel(info: &TerminalInfo) -> bool {
    matches!(info.name, TerminalName::WindowsTerminal)
        || terminal_field_contains(info.term.as_deref(), "sixel")
        || terminal_field_contains(info.term.as_deref(), "mlterm")
        || terminal_field_contains(info.term.as_deref(), "foot")
}

fn terminal_field_contains(value: Option<&str>, needle: &str) -> bool {
    value.is_some_and(|value| value.to_ascii_lowercase().contains(needle))
}

fn version_is_at_least(version: Option<&str>, minimum: (u64, u64, u64)) -> bool {
    parse_dotted_version(version).is_some_and(|version| version >= minimum)
}

/// Compares a version that may carry a prerelease suffix, such as the
/// `3.7.10beta1` an iTerm2 beta reports, against `minimum`.
///
/// `parse_dotted_version` stays strict on purpose, so a version it parses is
/// still compared exactly, through [`version_is_at_least`]. Only a version that
/// strict parser rejects falls through to reading the leading digits of each
/// dotted component: `3.7.10beta1` counts as `3.7.10` while `3.5.9beta2` stays
/// below the minimum, and a fourth component still fails as it does there.
///
/// The text after those digits is validated instead of ignored: only the final
/// component may carry a prerelease tag, and that tag must be ASCII letters
/// followed by optional digits, optionally separated from the number by a
/// hyphen. A version such as `beta.7.10`, `3beta1.7.10`, or `3.7.10beta1extra`
/// is therefore malformed and never compares as supported.
fn version_prefix_is_at_least(version: Option<&str>, minimum: (u64, u64, u64)) -> bool {
    if version_is_at_least(version, minimum) {
        return true;
    }

    let Some(version) = version else {
        return false;
    };

    let parts = version.split('.').collect::<Vec<_>>();
    if parts.len() > 3 {
        return false;
    }

    let mut components = [0u64; 3];
    for (index, part) in parts.iter().enumerate() {
        // A prerelease tag is only meaningful on the final component. A missing
        // component stays 0, as it does in `parse_dotted_version`.
        let is_final = index + 1 == parts.len();
        let Some(value) = parse_version_component(part, is_final) else {
            return false;
        };
        components[index] = value;
    }

    let [major, minor, patch] = components;
    (major, minor, patch) >= minimum
}

/// Parses one dotted version component from its leading digits.
///
/// A component with no leading digits, or with text after them that
/// [`is_prerelease_suffix`] rejects, is malformed and returns `None`.
fn parse_version_component(component: &str, allow_suffix: bool) -> Option<u64> {
    let (digits, suffix) = match component.split_once(|character: char| !character.is_ascii_digit())
    {
        Some((digits, suffix)) => (digits, Some(suffix)),
        None => (component, None),
    };
    if digits.is_empty() {
        return None;
    }

    if let Some(suffix) = suffix
        && (!allow_suffix || !is_prerelease_suffix(suffix))
    {
        return None;
    }

    digits.parse().ok()
}

/// Reports whether the text after a component's digits is a prerelease tag:
/// ASCII letters followed by optional digits, with an optional leading hyphen,
/// as in `beta1`, `rc`, or `-beta1`.
fn is_prerelease_suffix(suffix: &str) -> bool {
    let tag = suffix.strip_prefix('-').unwrap_or(suffix);
    if tag.is_empty() {
        return false;
    }

    match tag
        .char_indices()
        .find_map(|(index, character)| character.is_ascii_digit().then_some(index))
    {
        Some(index) => {
            tag[..index]
                .chars()
                .all(|character| character.is_ascii_alphabetic())
                && tag[index..]
                    .chars()
                    .all(|character| character.is_ascii_digit())
        }
        None => tag.chars().all(|character| character.is_ascii_alphabetic()),
    }
}

fn parse_dotted_version(version: Option<&str>) -> Option<(u64, u64, u64)> {
    let version = version?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;

    if parts.next().is_some() {
        return None;
    }

    Some((major, minor, patch))
}

#[cfg(test)]
#[path = "images_tests.rs"]
pub(crate) mod tests;
