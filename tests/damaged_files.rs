//! Decodes many damaged files of every format, each at once and in small pieces.

mod common;

use std::num::NonZeroU32;

use lzma_sdk::xz::BlockHeader;
use lzma_sdk::{
    AloneDecoder, BranchFilter, Decoder, DecoderOptions, Error, Filter, LzipDecoder, Lzma2Decoder,
    Lzma2Options, LzmaAction, LzmaOptions, ThreadedDecoder, ThreadedDecoderOptions, XzOptions,
};

use common::{decode, lzip_member, lzma_file, text, FileDecoder, BUFFER_SIZES};

const MUTATIONS: u32 = 3000;
const DICT_SIZE: u32 = 1 << 12;

/// Enough for the files before they are damaged, but not for all dictionary sizes.
const MEMORY_LIMIT: u64 = 1 << 20;

/// Most output of truncated data that a decoder may leave out.
const MAX_MISSING: usize = 273;

struct Random(u32);

impl Random {
    /// Returns a number below `limit`.
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 4) as usize % limit
    }

    /// Returns a range in `0..len` that is not empty.
    fn part(&mut self, len: usize) -> std::ops::Range<usize> {
        let start = self.below(len);
        // Most parts are short, so that what follows still has a meaning.
        let most = if self.below(4) == 0 { len } else { 8 };
        start..len.min(start + 1 + self.below(most))
    }

    /// Returns a damaged copy of `file`.
    fn damage(&mut self, file: &[u8]) -> Vec<u8> {
        let mut bad = file.to_vec();
        match self.below(8) {
            0 => bad.truncate(self.below(file.len())),
            1 => drop(bad.drain(self.part(file.len()))),
            2 => {
                let part = self.part(file.len());
                let end = part.end;
                bad.splice(end..end, file[part].iter().copied());
            }
            _ => {
                for _ in 0..=self.below(3) {
                    let position = self.below(bad.len());
                    bad[position] = match self.below(3) {
                        0 => bad[position] ^ (1 << self.below(8)),
                        1 => [0, 1, 0x7f, 0x80, 0xff][self.below(5)],
                        _ => self.below(256) as u8,
                    };
                }
            }
        }
        bad
    }

    /// Returns small sizes of the input pieces and of the output buffer.
    fn buffer_sizes(&mut self) -> (usize, usize) {
        (1 + self.below(30), 1 + self.below(60))
    }
}

/// Checks the memory of a decoder after every call.
struct Checked<T> {
    decoder: T,
    /// The decoder needs more than the limit, so the next call must say so. Only a byte that the decoder
    /// has held back comes before that.
    is_over_limit: bool,
}

impl<T: FileDecoder> Checked<T> {
    fn new(decoder: T) -> Self {
        Self {
            decoder,
            is_over_limit: false,
        }
    }
}

impl<T: FileDecoder> FileDecoder for Checked<T> {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize), Error> {
        let result = self.decoder.process(input, output, action);
        let has_failed = matches!(result, Err(Error::MemoryLimit { .. }));
        let is_allowed = has_failed || result == Ok((0, 1));
        assert!(is_allowed || !self.is_over_limit, "the limit has no effect");
        self.is_over_limit = self.memory_usage() > self.memory_limit();
        assert!(
            !has_failed || self.is_over_limit,
            "the limit is high enough"
        );
        result
    }

    fn reset(&mut self) {
        self.decoder.reset();
        self.is_over_limit = false;
    }

    fn is_finished(&self) -> bool {
        self.decoder.is_finished()
    }

    fn totals(&self) -> (u64, u64) {
        self.decoder.totals()
    }

    fn memory_limit(&self) -> u64 {
        self.decoder.memory_limit()
    }

    fn set_memory_limit(&mut self, limit: u64) -> Result<(), Error> {
        self.decoder.set_memory_limit(limit)
    }

    fn memory_usage(&self) -> u64 {
        self.decoder.memory_usage()
    }
}

/// Raw LZMA2 has no memory limit, because the caller chooses the dictionary.
impl FileDecoder for Lzma2Decoder {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize), Error> {
        self.process(input, output, action)
    }

    fn reset(&mut self) {
        self.reset();
    }

    fn is_finished(&self) -> bool {
        self.is_finished()
    }

    fn totals(&self) -> (u64, u64) {
        (self.total_in(), self.total_out())
    }

    fn memory_limit(&self) -> u64 {
        u64::MAX
    }

    fn set_memory_limit(&mut self, _limit: u64) -> Result<(), Error> {
        unreachable!()
    }

    fn memory_usage(&self) -> u64 {
        0
    }
}

type Decoded = (Vec<u8>, Result<(), Error>);

fn is_memory_limit(decoded: &Decoded) -> bool {
    matches!(decoded.1, Err(Error::MemoryLimit { .. }))
}

fn assert_same(first: &Decoded, second: &Decoded, context: &str) {
    assert_eq!(first.1, second.1, "{context}");
    let (first_len, second_len) = (first.0.len(), second.0.len());
    let len = first_len.min(second_len);
    assert!(first.0[..len] == second.0[..len], "{context}");
    let missing = first_len.max(second_len) - len;
    match first.1 {
        Err(Error::InputEof) => assert!(missing <= MAX_MISSING, "{context}: {missing} bytes"),
        // How much comes before damaged data depends on the buffers here.
        Err(Error::Data) if cfg!(feature = "sdk-9-20") => {}
        _ => assert_eq!(missing, 0, "{context}"),
    }
}

/// Damages `file` in many ways and decodes the results. Returns how many of them need too much memory.
fn check<T: FileDecoder>(
    file: &[u8],
    data: &[u8],
    seed: u32,
    decoder: T,
    damage: impl Fn(&mut Random, &[u8]) -> Vec<u8>,
    repair: impl Fn(&mut [u8]),
) -> u32 {
    let mut decoder = Checked::new(decoder);
    assert!(decode(&mut decoder, file, BUFFER_SIZES[0]) == (data.to_vec(), Ok(())));
    let mut random = Random(seed);
    let mut failed = 0;
    let mut over_limit = 0;
    for number in 0..MUTATIONS {
        let mut bad = damage(&mut random, file);
        if number % 2 == 0 {
            repair(&mut bad);
        }
        let sizes = random.buffer_sizes();
        decoder.reset();
        let whole = decode(&mut decoder, &bad, BUFFER_SIZES[0]);
        decoder.reset();
        let pieces = decode(&mut decoder, &bad, sizes);
        let context = format!("seed {seed}, mutation {number}, buffers of {sizes:?}");
        assert_same(&whole, &pieces, &context);
        failed += u32::from(whole.1.is_err());
        over_limit += u32::from(is_memory_limit(&whole));
    }
    assert!(failed > MUTATIONS / 2, "only {failed} files are damaged");
    over_limit
}

fn lzma2_options() -> Lzma2Options {
    let lzma = LzmaOptions::default().with_dict_size(DICT_SIZE).unwrap();
    Lzma2Options::default().with_lzma_options(lzma)
}

fn options() -> DecoderOptions {
    DecoderOptions::new().with_memory_limit(MEMORY_LIMIT)
}

/// Returns a stream with several blocks.
fn xz_file(data: &[u8], filters: &[Filter], has_sizes: bool) -> Vec<u8> {
    let options = XzOptions::default()
        .with_lzma2_options(lzma2_options())
        .with_filters(filters)
        .with_block_size(data.len() as u64 / 3)
        .with_force_write_sizes_in_header(has_sizes);
    lzma_sdk::xz::compress(data, &options).unwrap().compressed
}

/// Writes the CRC32 of `start..end` to `field`, if both are in the file.
fn repair_crc(file: &mut [u8], start: usize, end: usize, field: usize) -> Option<()> {
    let crc = lzma_sdk::crc32(file.get(start..end)?);
    let field = file.get_mut(field..field.checked_add(4)?)?;
    field.copy_from_slice(&crc.to_le_bytes());
    Some(())
}

/// Repairs the headers of the stream and of its blocks, up to the first one without sizes.
fn repair_start(file: &mut [u8]) -> Option<()> {
    repair_crc(file, 6, 8, 8)?;
    let check_id = file[7];
    let mut offset = 12;
    loop {
        let size = match *file.get(offset)? {
            0 => return None,
            size => (usize::from(size) + 1) * 4,
        };
        let crc = offset + size - 4;
        repair_crc(file, offset, crc, crc)?;
        let header = BlockHeader::parse(&file[offset..], check_id).ok()?;
        let data_size = usize::try_from(header.compressed_size()?).ok()?;
        let check_size = lzma_sdk::xz::Check::size_from_id(check_id)?;
        offset = offset
            .checked_add(size)?
            .checked_add(data_size.checked_next_multiple_of(4)?)?
            .checked_add(check_size)?;
    }
}

/// Repairs the footer and the index before it.
fn repair_end(file: &mut [u8]) -> Option<()> {
    let footer = file.len().checked_sub(12)?;
    repair_crc(file, footer + 4, footer + 10, footer)?;
    let size = u32::from_le_bytes(file[footer + 4..footer + 8].try_into().ok()?);
    let index_size = (size as usize).checked_add(1)?.checked_mul(4)?;
    let index = footer.checked_sub(index_size)?;
    repair_crc(file, index, footer - 4, footer - 4)
}

fn repair_xz(file: &mut [u8]) {
    repair_start(file);
    repair_end(file);
}

/// Returns a damaged copy of `file`. Some copies only have another dictionary size in one block.
fn damage_xz(random: &mut Random, file: &[u8]) -> Vec<u8> {
    if random.below(10) != 0 {
        return random.damage(file);
    }
    // The ID of the LZMA2 filter and the size of its properties.
    let filters = file.windows(2).enumerate();
    let filters = filters.filter(|(_, bytes)| *bytes == [0x21, 1]);
    let filters: Vec<usize> = filters.map(|(offset, _)| offset).collect();
    let mut bad = file.to_vec();
    bad[filters[random.below(filters.len())] + 2] = random.below(41) as u8;
    bad
}

#[test]
fn xz_files_with_sizes() {
    let data = text(600, 100);
    let filters = [Filter::Delta { distance: 3 }, BranchFilter::X86.into()];
    let file = xz_file(&data, &filters, true);
    let decoder = Decoder::with_options(options()).unwrap();
    let over_limit = check(&file, &data, 1, decoder, damage_xz, repair_xz);
    assert!(over_limit > MUTATIONS / 200, "only {over_limit} files");
}

#[test]
fn xz_files_without_sizes() {
    let data = text(600, 100);
    let file = xz_file(&data, &[], false);
    let decoder = Decoder::with_options(options()).unwrap();
    let over_limit = check(&file, &data, 2, decoder, damage_xz, repair_xz);
    assert!(over_limit > MUTATIONS / 200, "only {over_limit} files");
}

#[test]
fn xz_files_in_threads() {
    let data = text(600, 100);
    let file = xz_file(&data, &[Filter::Delta { distance: 1 }], true);
    let threads = NonZeroU32::new(3).unwrap();
    let mut random = Random(3);
    let mut decoder = Checked::new(Decoder::with_options(options()).unwrap());
    let threaded = ThreadedDecoder::new(ThreadedDecoderOptions::new(options(), threads));
    let mut threaded = Checked::new(threaded.unwrap());
    let mut over_limit = 0;
    // Every file needs new threads, which takes longer than to decode it.
    let mutations = MUTATIONS / 10;
    for number in 0..mutations {
        let mut bad = damage_xz(&mut random, &file);
        repair_xz(&mut bad);
        decoder.reset();
        let expected = decode(&mut decoder, &bad, BUFFER_SIZES[0]);
        for sizes in [BUFFER_SIZES[0], random.buffer_sizes()] {
            threaded.reset();
            let decoded = decode(&mut threaded, &bad, sizes);
            let context = format!("mutation {number}, buffers of {sizes:?}");
            assert_same(&decoded, &expected, &context);
        }
        over_limit += u32::from(is_memory_limit(&expected));
    }
    assert!(over_limit > mutations / 100, "only {over_limit} files");
}

#[test]
fn lzma_files() {
    let data = text(400, 100);
    let file = lzma_file(&data, DICT_SIZE);
    let decoder = AloneDecoder::with_memory_limit(MEMORY_LIMIT).unwrap();
    check(&file, &data, 4, decoder, Random::damage, |_| {});
}

#[test]
fn lzip_files() {
    let data = text(200, 100);
    let file = [lzip_member(&data, 1, 12), lzip_member(&data, 0, 12)].concat();
    let decoder = LzipDecoder::with_options(options()).unwrap();
    check(&file, &data.repeat(2), 5, decoder, Random::damage, |_| {});
}

#[test]
fn raw_lzma2() {
    let data = text(400, 100);
    let encoded = lzma_sdk::lzma2::compress(&data, &lzma2_options()).unwrap();
    // The second part starts with a new dictionary.
    let (_, chunks) = encoded.compressed.split_last().unwrap();
    let file = [chunks, &encoded.compressed].concat();
    let decoder = Lzma2Decoder::new(encoded.property).unwrap();
    check(&file, &data.repeat(2), 6, decoder, Random::damage, |_| {});
}

#[cfg(not(feature = "sdk-9-20"))]
mod archives {
    use std::io::{self, Cursor, Read, Seek, SeekFrom};

    use lzma_sdk::lzma::EndMarkerMode;
    use lzma_sdk::{Archive, ArchiveEntry, ArchiveLimits, Error};

    use super::common::{raw_lzma, text};
    use super::{repair_crc, Random, DICT_SIZE, MUTATIONS};

    const MAX_BLOCK_SIZE: u64 = 1 << 16;

    /// Returns at most `max_len` bytes per call.
    struct ShortReader {
        inner: Cursor<Vec<u8>>,
        max_len: usize,
    }

    impl Read for ShortReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len().min(self.max_len);
            self.inner.read(&mut buf[..len])
        }
    }

    impl Seek for ShortReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// Encodes a number below 2^14 as in the archive header.
    fn number(value: usize) -> [u8; 2] {
        [0x80 | (value >> 8) as u8, value as u8]
    }

    /// Returns an archive with the files `a` and `b` in one LZMA block.
    fn archive(a: &[u8], b: &[u8]) -> Vec<u8> {
        let data = [a, b].concat();
        let packed = raw_lzma(&data, DICT_SIZE, EndMarkerMode::Disabled);
        let checksums = [a, b].map(|file| lzma_sdk::crc32(file).to_le_bytes());
        let header = [
            // One packed stream.
            &[1, 4, 6, 0, 1, 9][..],
            &number(packed.len()),
            // One folder with an LZMA coder.
            &[0, 7, 0x0b, 1, 0, 1, 0x23, 3, 1, 1, 5, 0x5d],
            &DICT_SIZE.to_le_bytes(),
            &[0x0c],
            &number(data.len()),
            // Two files in the folder, the size of the first one, and both checksums.
            &[0, 8, 0x0d, 2, 9],
            &number(a.len()),
            &[0x0a, 1],
            &checksums.concat(),
            // The names.
            &[0, 0, 5, 2, 0x11, 9, 0, b'a', 0, 0, 0, b'b', 0, 0, 0, 0, 0],
        ]
        .concat();
        let mut archive = [
            &b"7z\xbc\xaf\x27\x1c\x00\x04"[..],
            &[0; 4],
            &(packed.len() as u64).to_le_bytes(),
            &(header.len() as u64).to_le_bytes(),
            &[0; 4],
            &packed,
            &header,
        ]
        .concat();
        repair(&mut archive).unwrap();
        archive
    }

    /// Repairs the CRC32 of the header at the end and of the one at the start.
    fn repair(archive: &mut [u8]) -> Option<()> {
        let field = |offset: usize| {
            let bytes = archive.get(offset..offset + 8)?;
            usize::try_from(u64::from_le_bytes(bytes.try_into().ok()?)).ok()
        };
        let start = field(12)?.checked_add(32)?;
        let end = start.checked_add(field(20)?)?;
        repair_crc(archive, start, end, 28);
        repair_crc(archive, 12, 32, 8)
    }

    type Files = Vec<Result<Vec<u8>, Error>>;

    /// Reads all entries.
    fn read(archive: &[u8], max_len: usize) -> Result<(Vec<ArchiveEntry>, Files), Error> {
        let reader = ShortReader {
            inner: Cursor::new(archive.to_vec()),
            max_len,
        };
        let limits = ArchiveLimits::new()
            .max_entries(100)
            .max_block_size(MAX_BLOCK_SIZE);
        let mut archive = Archive::open_reader_with_limits(reader, limits)?;
        let files = (0..archive.entries().len()).map(|index| archive.read_file(index));
        let files: Files = files.collect();
        let mut sizes = files.iter().flatten().map(Vec::len);
        assert!(sizes.all(|size| size as u64 <= MAX_BLOCK_SIZE));
        Ok((archive.entries().to_vec(), files))
    }

    #[test]
    fn archive_files() {
        let data = text(400, 100);
        let (a, b) = data.split_at(150);
        let file = archive(a, b);
        let (entries, files) = read(&file, usize::MAX).unwrap();
        assert_eq!([&entries[0].name, &entries[1].name], ["a", "b"]);
        assert!(files == [Ok(a.to_vec()), Ok(b.to_vec())]);

        let mut random = Random(7);
        let mut opened = 0;
        for number in 0..MUTATIONS {
            let mut bad = random.damage(&file);
            if number % 2 == 0 {
                repair(&mut bad);
            }
            let whole = read(&bad, usize::MAX);
            let pieces = read(&bad, 1 + random.below(30));
            assert!(whole == pieces, "mutation {number}");
            opened += u32::from(whole.is_ok());
        }
        assert!(opened > MUTATIONS / 10, "only {opened} archives open");
    }
}
