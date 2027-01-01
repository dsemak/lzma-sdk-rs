//! Decoder that detects the format of a file.

use std::fmt;

use crate::check::Check;
use crate::decode::{check_memory_limit, BASE_MEMORY};
use crate::error::{Error, Result};
use crate::xz;
use crate::{fmt_coder, AloneDecoder, CheckNotice, DecoderOptions, LzipDecoder, LzmaAction};

/// The file formats that [`Decoder`] can tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// The `.xz` format.
    Xz,
    /// The `.lz` format.
    Lzip,
    /// The `.lzma` format.
    Lzma,
}

impl Format {
    /// Returns the format of a file that starts with this byte.
    ///
    /// A `.lzma` file has no magic bytes, so it is what remains. `L` could also start a `.lzma` file, but
    /// only one with a sum of `lc` and `lp` that the decoder refuses.
    fn from_first_byte(byte: u8) -> Self {
        match byte {
            0xfd => Self::Xz,
            b'L' => Self::Lzip,
            _ => Self::Lzma,
        }
    }
}

// A box would need an allocation that aborts if there is no memory.
#[allow(clippy::large_enum_variant)]
enum FormatDecoder {
    Xz(xz::Decoder),
    Lzip(LzipDecoder),
    Lzma(AloneDecoder),
}

impl FormatDecoder {
    fn new(format: Format, options: DecoderOptions) -> Result<Self> {
        Ok(match format {
            Format::Xz => Self::Xz(xz::Decoder::with_options(options)?),
            Format::Lzip => Self::Lzip(LzipDecoder::with_options(options)?),
            Format::Lzma => Self::Lzma(AloneDecoder::for_unknown_file(options)),
        })
    }

    fn format(&self) -> Format {
        match self {
            Self::Xz(_) => Format::Xz,
            Self::Lzip(_) => Format::Lzip,
            Self::Lzma(_) => Format::Lzma,
        }
    }
}

/// Calls a method that the decoders of all formats have.
macro_rules! call {
    ($decoder:expr, $method:ident($($argument:expr),*)) => {
        match $decoder {
            FormatDecoder::Xz(decoder) => decoder.$method($($argument),*),
            FormatDecoder::Lzip(decoder) => decoder.$method($($argument),*),
            FormatDecoder::Lzma(decoder) => decoder.$method($($argument),*),
        }
    };
}

/// Stateful decoder for `.xz`, `.lz` and `.lzma` files.
///
/// The first byte decides which format it is: `0xfd` is `.xz`, `L` is `.lz`, and everything else is
/// `.lzma`. That format has no magic bytes, so the decoder refuses headers that are valid but unlikely.
/// It accepts a dictionary size of 2^n, 2^n + 2^(n-1), 0 or `u32::MAX`, an uncompressed size below
/// 256 GiB or an unknown one, and `lc` and `lp` with a sum of at most 4. [`AloneDecoder`] reads other
/// `.lzma` files.
///
/// # Options
///
/// `.xz` and `.lz` files are decoded as by [`Decoder`](crate::Decoder) and [`LzipDecoder`]. A `.lzma`
/// file has no integrity check, so [`DecoderOptions::with_ignore_check`] has no effect, and
/// [`Self::check_notice`] returns [`CheckNotice::NoCheck`] or [`CheckNotice::Check`] with the ID 0 after
/// the first byte if the options ask for it.
///
/// # Data after the end
///
/// By default the decoder accepts several streams. After an `.xz` stream only padding and other streams
/// may follow. After the last member of an `.lz` file the decoder is finished at the first byte that does
/// not belong to a member. `lzma_auto_decoder` of `liblzma` reports an error there. Here the caller can
/// tell that other data follows by the input that is left once [`Self::is_finished`] returns `true`.
/// Up to three bytes of it may be consumed, see [`LzipDecoder`]. Nothing may follow after a `.lzma`
/// stream, and other data is [`Error::Data`].
///
/// With [`DecoderOptions::with_concatenated`] set to `false` the decoder is finished after the first
/// stream and does not consume what follows, in all formats.
pub struct Decoder {
    options: DecoderOptions,
    /// The format of the current file, or `None` before its first byte.
    format: Option<Format>,
    /// The decoder of the current file or the last one. It has the same options.
    decoder: Option<FormatDecoder>,
}

impl Decoder {
    /// Creates a new decoder with the default options.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::with_options`].
    pub fn new() -> Result<Self> {
        Self::with_options(DecoderOptions::default())
    }

    /// Creates a new decoder.
    ///
    /// The memory for the data is allocated when the headers are read.
    ///
    /// # Arguments
    ///
    /// * `options` - The memory limit and what to do with several streams and with integrity checks.
    ///
    /// # Errors
    ///
    /// At present this does not fail. If an allocation fails, [`Self::process`] returns [`Error::Mem`].
    pub fn with_options(options: DecoderOptions) -> Result<Self> {
        Ok(Self {
            options,
            format: None,
            decoder: None,
        })
    }

    /// Resets the decoder so it can process a new file of any format, also after an error.
    ///
    /// The options and the last memory limit stay. The memory is kept until the format of the next file
    /// is known.
    pub fn reset(&mut self) {
        self.format = None;
        if let Some(decoder) = &mut self.decoder {
            call!(decoder, reset());
        }
    }

    /// Decodes a chunk of input into `output`.
    ///
    /// Returns the number of input bytes consumed and output bytes written. [`LzmaAction::Finish`] only
    /// says that no input follows after `input`. The output may be of any size: repeat the call with the
    /// input that is left until [`Self::is_finished`] returns `true`.
    ///
    /// If the options ask for it, the call stops at the start of a stream, and [`Self::check_notice`]
    /// tells why. The next call goes on.
    ///
    /// # Errors
    ///
    /// Errors in the input are:
    ///
    /// - [`Error::NoArchive`] if the input is not a file of one of the formats
    /// - [`Error::Data`] if the input is damaged, or if other data follows where the format does not
    ///   allow it
    /// - [`Error::Crc`] if an integrity check is wrong
    /// - [`Error::Unsupported`] if the file uses a version, an option or a filter that is not known, or a
    ///   filter that the selected SDK version does not have
    /// - [`Error::Mem`] if an allocation has failed
    ///
    /// After one of them every call returns the same error until [`Self::reset`] is called.
    ///
    /// The errors that follow do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`] if the next data needs more memory than the limit. Go on after
    ///   [`Self::set_memory_limit`]
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`] if the input is truncated or empty
    /// - [`Error::OutputEof`] with [`LzmaAction::Finish`] if `output` is empty and there is more to
    ///   write
    /// - [`Error::Param`] for an action that only encoders have
    ///
    /// If a call uses input or writes output before it finds an error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged data depends on the buffer sizes. Before
    /// SDK 23.01 the input count may leave out the input used just before damaged data. With newer
    /// versions it can differ by up to 4 bytes if the first byte of the `LZMA` data, or of such data in
    /// an `LZMA2` chunk, is wrong. If an `.xz` block has filters and its data goes on after the
    /// uncompressed size from the header, the input count can also include input after that place, up to
    /// what gives 16 KiB of data.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let decoder = match &mut self.decoder {
            Some(decoder) if self.format.is_some() => decoder,
            last => {
                if action.is_flush() {
                    return Err(Error::Param);
                }
                let Some(first) = input.first() else {
                    return if action.is_finish() {
                        Err(Error::InputEof)
                    } else {
                        Ok((0, 0))
                    };
                };
                let format = Format::from_first_byte(*first);
                self.format = Some(format);
                // The memory of another format goes before the new decoder allocates any.
                match last.take().filter(|last| last.format() == format) {
                    Some(decoder) => last.insert(decoder),
                    None => last.insert(FormatDecoder::new(format, self.options.clone())?),
                }
            }
        };
        call!(decoder, process(input, output, action))
    }

    /// Returns `true` once the decoder has finished.
    ///
    /// If it accepts several streams, this needs [`LzmaAction::Finish`] and the end of the input. An
    /// `.lz` file also ends where other data follows. Otherwise the decoder is finished after the first
    /// stream. A finished decoder does not consume more input.
    pub fn is_finished(&self) -> bool {
        self.decoder
            .as_ref()
            .is_some_and(|decoder| call!(decoder, is_finished()))
    }

    /// Returns the format of the file, or `None` before its first byte.
    ///
    /// After [`Error::NoArchive`] this is the format that the first byte stands for.
    pub fn format(&self) -> Option<Format> {
        self.format
    }

    /// Returns why the last call of [`Self::process`] has stopped at the start of a stream, or `None` if
    /// it has not. All output of the streams before it is written then.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        self.decoder
            .as_ref()
            .and_then(|decoder| call!(decoder, check_notice()))
    }

    /// Returns the check ID of the current stream, or `None` before it is known.
    ///
    /// A `.lzma` file has no check, which is the ID 0. See [`Check::from_id`].
    pub fn check_id(&self) -> Option<u8> {
        match (self.format?, self.decoder.as_ref()?) {
            (_, FormatDecoder::Xz(decoder)) => decoder.check_id(),
            (_, FormatDecoder::Lzip(decoder)) => decoder.check_id(),
            (_, FormatDecoder::Lzma(_)) => Some(Check::None.id()),
        }
    }

    /// Returns the memory limit in bytes. `u64::MAX` means no limit.
    pub fn memory_limit(&self) -> u64 {
        self.options.memory_limit
    }

    /// Changes the memory limit, at any time. `u64::MAX` means no limit.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`] if `limit` is less than [`Self::memory_usage`]. The old limit
    /// stays then.
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        match &mut self.decoder {
            Some(decoder) => call!(decoder, set_memory_limit(limit))?,
            None => check_memory_limit(BASE_MEMORY, limit)?,
        }
        self.options.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses for the current data or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`] this is the memory that the next data needs. The same is true after a
    /// failed allocation for the data, until [`Self::reset`] is called. The number is the most that the
    /// decoder requests. It does not include the overhead of the system allocator.
    pub fn memory_usage(&self) -> u64 {
        self.decoder
            .as_ref()
            .map_or(BASE_MEMORY, |decoder| call!(decoder, memory_usage()))
    }

    /// Returns the total number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.decoder
            .as_ref()
            .map_or(0, |decoder| call!(decoder, total_in()))
    }

    /// Returns the total number of decoded bytes produced so far.
    pub fn total_out(&self) -> u64 {
        self.decoder
            .as_ref()
            .map_or(0, |decoder| call!(decoder, total_out()))
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "AutoDecoder", totals, self.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use crate::testing::alloc::{allocated_size, measure_memory, with_allocations};
    use crate::{
        AloneEncoder, DecoderOptions, Error, Lzma2Options, LzmaAction, LzmaOptions, XzOptions,
    };

    use super::{Decoder, BASE_MEMORY};

    fn payload() -> Vec<u8> {
        b"three formats, one decoder; ".repeat(1000)
    }

    /// Returns files of all formats with `payload` and this dictionary size, which must be a power of
    /// two.
    fn files(dict_size: u32) -> [Vec<u8>; 3] {
        let data = payload();
        let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
        let lzma2 = Lzma2Options::default().with_lzma_options(lzma.clone());
        let options = XzOptions::default().with_lzma2_options(lzma2);
        let xz = crate::xz::compress(&data, &options).unwrap().compressed;

        let mut alone = vec![0; data.len()];
        let mut encoder = AloneEncoder::new(lzma).unwrap();
        let (_, len) = encoder
            .process(&data, &mut alone, LzmaAction::Finish)
            .unwrap();
        assert!(encoder.is_finished());
        alone.truncate(len);

        let encoded = &alone[crate::LZMA_ALONE_HEADER_SIZE..];
        let dict_code = u8::try_from(dict_size.ilog2()).unwrap();
        let lzip = [
            &b"LZIP\x01"[..],
            &[dict_code],
            encoded,
            &crate::crc32(&data).to_le_bytes(),
            &(data.len() as u64).to_le_bytes(),
            &(encoded.len() as u64 + 26).to_le_bytes(),
        ]
        .concat();
        [xz, lzip, alone]
    }

    /// Decodes into `buffer` and drops the output, so that only the decoder needs memory.
    fn decode(decoder: &mut Decoder, input: &[u8], buffer: &mut [u8]) -> Result<u64, Error> {
        let mut offset = 0;
        while !decoder.is_finished() {
            offset += decoder
                .process(&input[offset..], buffer, LzmaAction::Finish)?
                .0;
        }
        Ok(decoder.total_out())
    }

    #[test]
    fn the_memory_usage_is_the_most_that_the_decoder_requests() {
        assert!(size_of::<Decoder>() as u64 + 256 <= BASE_MEMORY);

        let len = payload().len() as u64;
        let mut buffer = [0; 1000];
        for dict_size in [1 << 12, 1 << 16, 1 << 22, 1 << 24] {
            for input in files(dict_size) {
                let (usage, used) = measure_memory(|| {
                    let mut decoder = Box::new(Decoder::new().unwrap());
                    assert_eq!(decode(&mut decoder, &input, &mut buffer), Ok(len));
                    decoder.memory_usage()
                });
                assert!(used <= usage, "{dict_size}: {used} is more than {usage}");
                assert!(used + (1 << 13) >= usage, "{dict_size}: {used} of {usage}");

                let options = DecoderOptions::new().with_memory_limit(usage - 1);
                let mut decoder = Decoder::with_options(options).unwrap();
                let (result, used) = measure_memory(|| decode(&mut decoder, &input, &mut buffer));
                let error = Error::MemoryLimit {
                    required: usage,
                    limit: usage - 1,
                };
                assert_eq!(result, Err(error), "{dict_size}");
                assert!(used < 256, "{dict_size}: {used} bytes over the limit");
            }
        }
    }

    #[test]
    fn files_never_need_memory_for_two_decoders() {
        let len = payload().len() as u64;
        let mut buffer = [0; 1000];
        let mut inputs = Vec::new();
        for dict_size in [1 << 20, 1 << 22, 1 << 12, 1 << 22, 1 << 21] {
            let [xz, lzip, alone] = files(dict_size);
            inputs.extend([alone.clone(), xz.clone(), lzip.clone(), alone, lzip, xz]);
        }
        let mut limit = 0;
        for input in files(1 << 22) {
            let mut decoder = Decoder::new().unwrap();
            decode(&mut decoder, &input, &mut buffer).unwrap();
            limit = limit.max(decoder.memory_usage());
        }

        let options = DecoderOptions::new().with_memory_limit(limit);
        let ((), used) = measure_memory(|| {
            let mut decoder = Decoder::with_options(options).unwrap();
            for input in &inputs {
                assert_eq!(decode(&mut decoder, input, &mut buffer), Ok(len));
                decoder.reset();
            }
        });
        assert!(used <= limit, "{used} is more than {limit}");
    }

    #[test]
    fn a_dictionary_of_the_same_size_is_kept_for_the_same_format() {
        let len = payload().len() as u64;
        let mut buffer = [0; 1000];
        for input in files(1 << 16) {
            let mut decoder = Decoder::new().unwrap();
            assert_eq!(decode(&mut decoder, &input, &mut buffer), Ok(len));
            decoder.reset();
            let old_size = allocated_size();
            assert_eq!(decode(&mut decoder, &input, &mut buffer), Ok(len));
            assert_eq!(allocated_size(), old_size);
        }
    }

    #[test]
    fn a_failed_allocation_is_reported_until_reset() {
        let len = payload().len() as u64;
        let mut buffer = [0; 1000];
        for (small, large) in files(1 << 12).iter().zip(files(1 << 16)) {
            let mut decoder = Decoder::new().unwrap();
            let mut count = 0;
            loop {
                // The decoder has the memory of another file when the allocation fails.
                decoder.reset();
                assert_eq!(decode(&mut decoder, small, &mut buffer), Ok(len));
                decoder.reset();
                let result = with_allocations(count, || decode(&mut decoder, &large, &mut buffer));
                let Err(error) = result else {
                    break;
                };
                assert_eq!(error, Error::Mem);
                let again = decoder.process(&large, &mut buffer, LzmaAction::Run);
                assert_eq!(again, Err(Error::Mem));

                decoder.reset();
                assert_eq!(decoder.memory_usage(), BASE_MEMORY);
                assert_eq!(decode(&mut decoder, &large, &mut buffer), Ok(len));
                count += 1;
            }
            // The LZMA2 decoder keeps its probabilities, and the others allocate them again.
            assert!((1..=2).contains(&count), "{count}");
        }
    }
}
