//! Printing of chains and of the list of filters.

use crate::Filter;

use super::table::{lzma_values, supported_filters, FilterEntry, Part, ValueKind, Values};
use super::{Chain, FilterKind, FilterSet, LastFilter, ShownOptions, Style};

impl Style {
    fn option_count(self, entry: &FilterEntry) -> usize {
        match self.options {
            ShownOptions::None => 0,
            ShownOptions::Encoder => entry.options.len(),
            ShownOptions::Decoder => entry.decoder_options,
        }
    }

    /// Returns what goes between the name of a filter and its first option.
    fn option_separator(self) -> char {
        if self.is_long {
            '='
        } else {
            ':'
        }
    }
}

impl Part {
    fn kind(&self) -> FilterKind {
        match self {
            Self::Filter(Filter::Branch { filter, .. }) => FilterKind::Branch(*filter),
            Self::Filter(Filter::Delta { .. }) => FilterKind::Delta,
            Self::Last(LastFilter::Lzma1(_)) => FilterKind::Lzma1,
            Self::Last(LastFilter::Lzma2(_)) => FilterKind::Lzma2,
        }
    }

    fn values(&self) -> Values {
        let mut values = Values::default();
        match self {
            Self::Filter(Filter::Branch { start_offset, .. }) => values[0] = *start_offset,
            Self::Filter(Filter::Delta { distance }) => values[0] = *distance,
            Self::Last(last) => values = lzma_values(last.options()),
        }
        values
    }
}

impl Chain {
    /// Returns all filters with LZMA1 or LZMA2 as the last one.
    fn parts(&self) -> impl Iterator<Item = Part> + '_ {
        let filters = self.filters.iter().map(|filter| Part::Filter(*filter));
        filters.chain([Part::Last(self.last)])
    }
}

pub(super) fn print_chain(chain: &Chain, style: Style) -> String {
    let mut text = String::new();
    for part in chain.parts() {
        let kind = part.kind();
        // `Chain::new` has checked that the SDK has the filters.
        let Some(entry) = supported_filters().find(|entry| entry.kind == kind) else {
            continue;
        };
        let is_first = text.is_empty();
        if !is_first && style.has_spaces {
            text.push(' ');
        }
        if style.is_long || (!is_first && !style.has_spaces) {
            text.push_str("--");
        }
        text.push_str(entry.name);

        let mut separator = style.option_separator();
        let options = &entry.options[..style.option_count(entry)];
        for (option, value) in options.iter().zip(part.values()) {
            if value == 0 && option.hides_zero {
                continue;
            }
            let value = match option.kind {
                ValueKind::Preset => continue,
                ValueKind::Name(names) => names[value as usize].to_string(),
                ValueKind::Number { is_size, .. } => number_text(value, is_size),
            };
            text.push_str(&format!("{separator}{}={value}", option.name));
            separator = ',';
        }
    }
    text
}

/// Lists all filters of a format that the selected SDK version has.
///
/// The filters are separated by spaces, or by line breaks if options are shown.
/// [`Style::with_spaces`] has no effect here.
///
/// ```
/// use lzma_sdk::filter_string::{list_filters, FilterSet, ShownOptions, Style};
///
/// // The list in `xz --filters-help`.
/// let list = list_filters(FilterSet::Xz, Style::new(ShownOptions::Encoder));
/// assert!(list.starts_with("lzma2:preset=<0-9[e]>,dict=<4KiB-"));
/// assert!(list.ends_with("\ndelta:dist=<1-256>"));
/// ```
pub fn list_filters(set: FilterSet, style: Style) -> String {
    let separator = match style.options {
        ShownOptions::None => " ",
        ShownOptions::Encoder | ShownOptions::Decoder => "\n",
    };
    supported_filters()
        .filter(|entry| set == FilterSet::All || entry.kind != FilterKind::Lzma1)
        .map(|entry| describe_filter(entry, style))
        .collect::<Vec<_>>()
        .join(separator)
}

/// Lists one filter like [`list_filters`]. Returns `None` if the selected SDK version does not have it.
pub fn list_filter(kind: FilterKind, style: Style) -> Option<String> {
    supported_filters()
        .find(|entry| entry.kind == kind)
        .map(|entry| describe_filter(entry, style))
}

fn describe_filter(entry: &FilterEntry, style: Style) -> String {
    let mut text = String::new();
    if style.is_long {
        text.push_str("--");
    }
    text.push_str(entry.name);
    let mut separator = style.option_separator();
    for option in &entry.options[..style.option_count(entry)] {
        let values = match option.kind {
            ValueKind::Preset => "0-9[e]".to_string(),
            ValueKind::Name(names) => names.join("|"),
            ValueKind::Number { min, max, is_size } => {
                format!(
                    "{}-{}",
                    number_text(min, is_size),
                    number_text(max, is_size)
                )
            }
        };
        text.push_str(&format!("{separator}{}=<{values}>", option.name));
        separator = ',';
    }
    text
}

/// Returns the number with the largest unit of which it is a multiple if it is a size.
fn number_text(number: u32, is_size: bool) -> String {
    let (unit, suffix) = match number.trailing_zeros() {
        _ if number == 0 || !is_size => (0, ""),
        30.. => (30, "GiB"),
        20.. => (20, "MiB"),
        10.. => (10, "KiB"),
        _ => (0, ""),
    };
    format!("{}{suffix}", number >> unit)
}
