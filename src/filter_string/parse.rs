//! Parser of filter strings.

use std::error::Error;
use std::fmt;

use crate::lzma2::MAX_LC_LP;
use crate::{Filter, Preset};

use super::table::{
    lzma_options, lzma_values, supported_filters, FilterEntry, OptionEntry, Part, ValueKind, Values,
};
use super::{Chain, FilterKind, FilterSet, LastFilter, LzmaFilterOptions};

const MAX_PARTS: usize = 4;

const UNSUPPORTED_PRESET: &str = "Unsupported preset";
const OUT_OF_RANGE: &str = "Value out of range";

/// Why and where a string is not a valid filter chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError {
    message: &'static str,
    position: usize,
}

impl ParseError {
    /// Returns the message, which is the same as in liblzma.
    pub fn message(&self) -> &'static str {
        self.message
    }

    /// Returns the offset in bytes at which the error is in the string. It is the length of the
    /// string if something is missing at the end.
    pub fn position(&self) -> usize {
        self.position
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for ParseError {}

pub(super) fn parse_chain(input: &str, set: FilterSet) -> Result<Chain, ParseError> {
    let mut parser = Parser {
        input: input.as_bytes(),
        position: 0,
    };
    parser.parse(set).map_err(|message| ParseError {
        message,
        position: parser.position,
    })
}

struct Parser<'a> {
    input: &'a [u8],
    /// Everything before this is valid. After an error this is its position.
    position: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a [u8] {
        &self.input[self.position..]
    }

    fn skip_spaces(&mut self) {
        self.position += count_while(self.rest(), |byte| byte == b' ');
    }

    fn parse(&mut self, set: FilterSet) -> Result<Chain, &'static str> {
        self.skip_spaces();
        match self.rest() {
            [] => Err("Empty string is not allowed, try '6' if a default value is needed"),
            [b'0'..=b'9', ..] => self.parse_preset_chain(),
            [b'-', b'0'..=b'9', ..] => {
                self.position += 1;
                self.parse_preset_chain()
            }
            _ => self.parse_filters(set),
        }
    }

    fn parse_preset_chain(&mut self) -> Result<Chain, &'static str> {
        let rest = self.rest();
        let len = count_while(rest, |byte| byte != b' ');
        if rest[len..].iter().any(|byte| *byte != b' ') {
            return Err(UNSUPPORTED_PRESET);
        }
        self.parse_preset(self.position + len).map(Chain::from)
    }

    /// Parses the preset that goes up to `end`.
    fn parse_preset(&mut self, end: usize) -> Result<Preset, &'static str> {
        let Some((level @ b'0'..=b'9', flags)) = self.input[self.position..end].split_first()
        else {
            return Err(UNSUPPORTED_PRESET);
        };
        let level = u32::from(level - b'0');
        self.position += 1;
        self.position += count_while(flags, |byte| byte == b'e');
        if self.position != end {
            return Err("Unsupported flag in the preset");
        }
        Preset::new(level)
            .map(|preset| preset.with_extreme(!flags.is_empty()))
            .map_err(|_| UNSUPPORTED_PRESET)
    }

    fn parse_filters(&mut self, set: FilterSet) -> Result<Chain, &'static str> {
        let mut parts = Vec::with_capacity(MAX_PARTS);
        loop {
            if parts.len() == MAX_PARTS {
                return Err("The maximum number of filters is four");
            }
            if self.rest().starts_with(b"--") {
                self.position += 2;
            }
            let len = filter_len(self.rest());
            if len == 0 {
                return Err("Filter name is missing");
            }
            parts.push(self.parse_filter(self.position + len, set)?);
            self.skip_spaces();
            if self.rest().is_empty() {
                break;
            }
        }
        Chain::from_parts(parts).ok_or("Invalid filter chain ('lzma2' missing at the end?)")
    }

    /// Parses the filter with its options that goes up to `end`.
    fn parse_filter(&mut self, end: usize, set: FilterSet) -> Result<Part, &'static str> {
        let text = &self.input[self.position..end];
        let name_len = count_while(text, |byte| !matches!(byte, b':' | b'='));
        let &FilterEntry { kind, options, .. } = supported_filters()
            .find(|entry| entry.name.as_bytes() == &text[..name_len])
            .ok_or("Unknown filter name")?;
        if kind == FilterKind::Lzma1 && set == FilterSet::Xz {
            return Err("This filter cannot be used in the .xz format");
        }

        self.position = end.min(self.position + name_len + 1);
        let mut values = default_values(kind);
        self.parse_options(end, options, &mut values)?;
        let part = Part::from_values(kind, &values);
        if let Part::Last(last) = &part {
            if last.options().lc + last.options().lp > MAX_LC_LP {
                return Err("The sum of lc and lp must not exceed 4");
            }
        }
        Ok(part)
    }

    fn parse_options(
        &mut self,
        end: usize,
        options: &[OptionEntry],
        values: &mut Values,
    ) -> Result<(), &'static str> {
        while self.position < end {
            if self.input[self.position] == b',' {
                self.position += 1;
                continue;
            }

            let text = &self.input[self.position..end];
            let text = &text[..count_while(text, |byte| byte != b',')];
            let option_end = self.position + text.len();
            let name_len = count_while(text, |byte| byte != b'=');
            if name_len == 0 || name_len == text.len() {
                return Err("Options must be 'name=value' pairs separated with commas");
            }
            let index = options
                .iter()
                .position(|option| option.name.as_bytes() == &text[..name_len])
                .ok_or("Unknown option name")?;
            self.position += name_len + 1;
            if self.position == option_end {
                return Err("Option value cannot be empty");
            }

            match options[index].kind {
                ValueKind::Preset => *values = preset_values(self.parse_preset(option_end)?),
                ValueKind::Name(names) => {
                    let value = &self.input[self.position..option_end];
                    let value = names.iter().position(|name| name.as_bytes() == value);
                    values[index] = value.ok_or("Invalid option value")? as u32;
                }
                ValueKind::Number { min, max, is_size } => {
                    let value = self.parse_number(option_end, is_size)?;
                    if !(min..=max).contains(&value) {
                        return Err(OUT_OF_RANGE);
                    }
                    values[index] = value;
                }
            }
            self.position = option_end;
        }
        Ok(())
    }

    /// Parses the number that goes up to `end`. The position changes only if the suffix is wrong.
    fn parse_number(&mut self, end: usize, is_size: bool) -> Result<u32, &'static str> {
        let text = &self.input[self.position..end];
        let (digits, suffix) = text.split_at(count_while(text, |byte| byte.is_ascii_digit()));
        if digits.is_empty() {
            return Err("Value is not a non-negative decimal integer");
        }
        let number = digits
            .iter()
            .try_fold(0_u32, |number, digit| {
                number.checked_mul(10)?.checked_add((digit - b'0').into())
            })
            .ok_or(OUT_OF_RANGE)?;

        let Some((unit, suffix_end)) = suffix.split_first() else {
            return Ok(number);
        };
        let shift = match unit.to_ascii_lowercase() {
            b'k' => Some(10),
            b'm' => Some(20),
            b'g' => Some(30),
            _ => None,
        };
        let shift = shift.filter(|_| matches!(suffix_end, b"" | b"i" | b"B" | b"iB"));
        match shift {
            Some(shift) if is_size => number.checked_mul(1 << shift).ok_or(OUT_OF_RANGE),
            _ => {
                self.position += digits.len();
                Err(if is_size {
                    "Invalid multiplier suffix (KiB, MiB, or GiB)"
                } else {
                    "This option does not support any multiplier suffixes"
                })
            }
        }
    }
}

impl Part {
    fn from_values(kind: FilterKind, values: &Values) -> Self {
        match kind {
            FilterKind::Lzma1 => Self::Last(LastFilter::Lzma1(lzma_options(values))),
            FilterKind::Lzma2 => Self::Last(LastFilter::Lzma2(lzma_options(values))),
            FilterKind::Branch(filter) => Self::Filter(Filter::Branch {
                filter,
                start_offset: values[0],
            }),
            FilterKind::Delta => Self::Filter(Filter::Delta {
                distance: values[0],
            }),
        }
    }
}

impl Chain {
    /// Returns `None` if LZMA1 or LZMA2 is not the last part or not only there. The values of the filters
    /// must be valid.
    fn from_parts(mut parts: Vec<Part>) -> Option<Self> {
        let Some(Part::Last(last)) = parts.pop() else {
            return None;
        };
        let filters = parts
            .into_iter()
            .map(|part| match part {
                Part::Filter(filter) => Some(filter),
                Part::Last(_) => None,
            })
            .collect::<Option<_>>()?;
        Some(Self { filters, last })
    }
}

/// Returns the values of a filter for which the string has no options.
fn default_values(kind: FilterKind) -> Values {
    match kind {
        FilterKind::Lzma1 | FilterKind::Lzma2 => preset_values(Preset::DEFAULT),
        FilterKind::Branch(_) => Values::default(),
        FilterKind::Delta => {
            let mut values = Values::default();
            values[0] = 1;
            values
        }
    }
}

fn preset_values(preset: Preset) -> Values {
    lzma_values(&LzmaFilterOptions::from_preset(preset))
}

/// Returns the number of bytes at the start of `bytes` for which `condition` is true.
fn count_while(bytes: &[u8], condition: impl Fn(u8) -> bool) -> usize {
    bytes
        .iter()
        .position(|byte| !condition(*byte))
        .unwrap_or(bytes.len())
}

/// Returns the length of the filter at the start of `bytes`, which ends before a space or `--`.
fn filter_len(bytes: &[u8]) -> usize {
    let dashes = bytes.windows(2).position(|pair| pair == b"--");
    let bytes = &bytes[..dashes.unwrap_or(bytes.len())];
    count_while(bytes, |byte| byte != b' ')
}
