//! Semantic editor roles and immutable theme data shared by interactive backends.

use std::collections::BTreeMap;

use nu_ansi_term::Style;

pub use nu_ansi_term::Color;

use crate::highlighting::HighlightKind;

/// A partial style. Missing fields inherit from the style underneath it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StylePatch {
    /// Foreground color.
    pub fg: Option<Color>,
    /// Background color.
    pub bg: Option<Color>,
    /// Bold text.
    pub bold: Option<bool>,
    /// Dimmed text.
    pub dim: Option<bool>,
    /// Italic text.
    pub italic: Option<bool>,
    /// Underlined text.
    pub underline: Option<bool>,
    /// Reverse video.
    pub reverse: Option<bool>,
    /// Strikethrough text.
    pub strikethrough: Option<bool>,
}

impl StylePatch {
    /// Applies only specified fields to the given style.
    #[must_use]
    pub fn apply(self, mut style: Style) -> Style {
        style.foreground = self.fg.or(style.foreground);
        style.background = self.bg.or(style.background);
        style.is_bold = self.bold.unwrap_or(style.is_bold);
        style.is_dimmed = self.dim.unwrap_or(style.is_dimmed);
        style.is_italic = self.italic.unwrap_or(style.is_italic);
        style.is_underline = self.underline.unwrap_or(style.is_underline);
        style.is_reverse = self.reverse.unwrap_or(style.is_reverse);
        style.is_strikethrough = self.strikethrough.unwrap_or(style.is_strikethrough);
        style
    }
}

impl From<Style> for StylePatch {
    fn from(style: Style) -> Self {
        Self {
            fg: style.foreground,
            bg: style.background,
            bold: Some(style.is_bold),
            dim: Some(style.is_dimmed),
            italic: Some(style.is_italic),
            underline: Some(style.is_underline),
            reverse: Some(style.is_reverse),
            strikethrough: Some(style.is_strikethrough),
        }
    }
}

const SYNTAX: &[(&str, HighlightKind)] = &[
    ("syntax.default", HighlightKind::Default),
    ("syntax.comment", HighlightKind::Comment),
    ("syntax.arithmetic", HighlightKind::Arithmetic),
    ("syntax.parameter", HighlightKind::Parameter),
    (
        "syntax.command_substitution",
        HighlightKind::CommandSubstitution,
    ),
    ("syntax.quoted", HighlightKind::Quoted),
    ("syntax.operator", HighlightKind::Operator),
    ("syntax.assignment", HighlightKind::Assignment),
    ("syntax.hyphen_option", HighlightKind::HyphenOption),
    ("syntax.function", HighlightKind::Function),
    ("syntax.keyword", HighlightKind::Keyword),
    ("syntax.builtin", HighlightKind::Builtin),
    ("syntax.alias", HighlightKind::Alias),
    ("syntax.external_command", HighlightKind::ExternalCommand),
    ("syntax.not_found_command", HighlightKind::NotFoundCommand),
    ("syntax.unknown_command", HighlightKind::UnknownCommand),
];

type DefaultStyle = fn() -> Style;

const REEDLINE: &[(&str, DefaultStyle)] = &[
    ("history.suggestion", || Style::new().dimmed()),
    ("history.search_match", || Style::new().reverse()),
    ("completion.item", Style::new),
    ("completion.match", || Style::new().underline()),
    ("completion.selected", || Style::new().bold().reverse()),
    ("completion.selected_match", || {
        Style::new().bold().reverse().underline()
    }),
    ("completion.description", || Style::new().fg(Color::Yellow)),
    ("completion.directory", || Style::new().fg(Color::Green)),
    ("prompt.left", || Style::new().fg(Color::Default)),
    ("prompt.right", || Style::new().fg(Color::Fixed(5))),
    ("prompt.continuation", || Style::new().fg(Color::LightBlue)),
    ("prompt.indicator", || Style::new().fg(Color::Cyan)),
    ("input.selection", || Style::new().on(Color::LightGray)),
    ("input.background", Style::new),
];

/// Host overrides for the default interactive palette.
///
/// Hosts can build a copy off the rendering path and publish it as a single snapshot.
#[derive(Clone, Debug, Default)]
pub struct UiTheme {
    styles: BTreeMap<&'static str, StylePatch>,
}

impl UiTheme {
    /// Lists style paths and whether they are also supported by the VT backend.
    pub fn roles() -> impl Iterator<Item = (&'static str, bool)> {
        SYNTAX
            .iter()
            .map(|(path, _)| (*path, true))
            .chain(REEDLINE.iter().map(|(path, _)| (*path, false)))
    }

    /// Sets or removes an override. Returns false for an unknown role.
    pub fn set(&mut self, path: &str, patch: Option<StylePatch>) -> bool {
        let Some((role, _)) = Self::roles().find(|(role, _)| *role == path) else {
            return false;
        };
        if let Some(patch) = patch.filter(|patch| *patch != StylePatch::default()) {
            self.styles.insert(role, patch);
        } else {
            self.styles.remove(role);
        }
        true
    }

    /// Returns the explicitly configured fields for a role.
    pub fn overrides(&self, path: &str) -> StylePatch {
        self.styles.get(path).copied().unwrap_or_default()
    }

    /// Resolves a role against the standard BrushX palette.
    pub fn get(&self, path: &str) -> Option<StylePatch> {
        if let Some((selected, matched)) = match path {
            "completion.match" => Some((false, true)),
            "completion.selected" => Some((true, false)),
            "completion.selected_match" => Some((true, true)),
            _ => None,
        } {
            let item = self.overrides("completion.item").apply(Style::new());
            return Some(self.completion_style(item, selected, matched).into());
        }
        if path == "completion.directory" {
            return Some(self.directory_style().into());
        }
        let base = if let Some((_, kind)) = SYNTAX.iter().find(|(role, _)| *role == path) {
            crate::styles::kind_to_style(*kind, false)
        } else {
            let (_, default) = REEDLINE.iter().find(|(role, _)| *role == path)?;
            default()
        };
        Some(self.overrides(path).apply(base).into())
    }

    pub(crate) fn directory_style(&self) -> Style {
        let base = self
            .overrides("completion.item")
            .apply(Style::new().fg(Color::Green));
        self.overrides("completion.directory").apply(base)
    }

    pub(crate) fn completion_style(&self, mut base: Style, selected: bool, matched: bool) -> Style {
        if matched {
            base = self.overrides("completion.match").apply(base.underline());
        }
        if selected {
            base = self
                .overrides("completion.selected")
                .apply(base.bold().reverse());
        }
        if selected && matched {
            base = self.overrides("completion.selected_match").apply(base);
        }
        base
    }

    pub(crate) fn syntax_style(&self, kind: HighlightKind, italics: bool) -> Style {
        let base = crate::styles::kind_to_style(kind, italics);
        let Some((path, _)) = SYNTAX.iter().find(|(_, role)| *role == kind) else {
            return base;
        };
        self.overrides(path).apply(base)
    }
}
