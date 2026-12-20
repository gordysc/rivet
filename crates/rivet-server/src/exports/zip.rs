//! Streaming ZIP (and ZIP64) writer over [`crate::storage::Upload`], plus a reader for tests.
//!
//! Entries stream forward in constant memory using ZIP data descriptors (general-purpose bit 3)
//! and UTF-8 filenames (bit 11), so nothing buffers a whole day's messages or an uploaded file in
//! memory. Compression uses raw DEFLATE from `flate2` for text/JSON and STORE for already-compressed
//! media.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;

use anyhow::Context as _;
use axum::body::Bytes;
use flate2::read::DeflateDecoder;
use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::storage::Upload;

/// ZIP Local File Header signature (`PK\x03\x04`).
const SIG_LOCAL_HEADER: u32 = 0x0403_4b50;
/// ZIP Data Descriptor signature (`PK\x07\x08`).
const SIG_DATA_DESCRIPTOR: u32 = 0x0807_4b50;
/// ZIP Central Directory File Header signature (`PK\x01\x02`).
const SIG_CENTRAL_HEADER: u32 = 0x0201_4b50;
/// ZIP64 End of Central Directory Record signature (`PK\x06\x06`).
const SIG_ZIP64_EOCD: u32 = 0x0606_4b50;
/// ZIP64 End of Central Directory Locator signature (`PK\x07\x06`).
const SIG_ZIP64_LOCATOR: u32 = 0x0706_4b50;
/// ZIP End of Central Directory Record signature (`PK\x05\x06`).
const SIG_EOCD: u32 = 0x0605_4b50;
/// ZIP64 extra field header ID (`0x0001`).
const EXTRA_ZIP64: u16 = 0x0001;

/// General-purpose bit 3 (data descriptor follows data) and bit 11 (UTF-8 filename encoding).
const FLAGS_STREAM_UTF8: u16 = 0x0008 | 0x0800;
/// Version needed to extract standard DEFLATE + data descriptor entries (2.0).
const VERSION_DEFLATE: u16 = 20;
/// Version needed to extract ZIP64 entries (4.5).
const VERSION_ZIP64: u16 = 45;
/// UNIX regular file permissions (`-rw-r--r--`) in the upper 16 bits of external attributes.
const UNIX_REGULAR_FILE: u32 = 0o100_644 << 16;

/// Output buffer flush threshold (64 KiB) keeping memory constant while batching writes to `Upload`.
const FLUSH_CHUNK_BYTES: usize = 64 * 1024;
/// Reusable scratch buffer size (32 KiB) for raw DEFLATE output per compression step.
const DEFLATE_BUF_BYTES: usize = 32 * 1024;
/// Maximum uncompressed or compressed size for one individual 32-bit data-descriptor entry.
const MAX_SINGLE_ENTRY_BYTES: u64 = u32::MAX as u64 - 1;

/// Compression method stored in ZIP headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Uncompressed raw bytes (ZIP method 0), suited to already-compressed media.
    Store = 0,
    /// Raw DEFLATE compression (ZIP method 8), suited to JSON and plain text.
    Deflate = 8,
}

impl Method {
    /// Numeric ZIP compression method code.
    const fn code(self) -> u16 {
        self as u16
    }
}

/// Errors produced while writing a streaming ZIP archive.
#[derive(Debug, thiserror::Error)]
pub enum ZipError {
    /// Writing the next chunk would exceed the configured archive size cap.
    #[error("export size limit exceeded")]
    SizeLimitExceeded,
    /// Underlying object storage or compression error.
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

/// Metadata kept per entry to emit the Central Directory at the end of the stream.
struct CentralEntry {
    /// UTF-8 relative path inside the archive.
    name: String,
    /// Compression method used for this entry.
    method: Method,
    /// DOS modification time.
    dos_time: u16,
    /// DOS modification date.
    dos_date: u16,
    /// CRC-32 of the uncompressed bytes.
    crc32: u32,
    /// Compressed byte count written between Local File Header and Data Descriptor.
    compressed_size: u64,
    /// Original uncompressed byte count.
    uncompressed_size: u64,
    /// Byte offset of this entry's Local File Header from the start of the ZIP stream.
    local_header_offset: u64,
}

/// Active compression state for the entry currently being streamed.
enum EntryEncoder {
    /// Writes bytes directly without compression.
    Store,
    /// Streams bytes through raw DEFLATE into a reusable scratch buffer.
    Deflate {
        /// Stateful raw DEFLATE compressor.
        compress: Compress,
        /// Reusable output buffer avoiding per-chunk heap allocations.
        scratch: Vec<u8>,
    },
}

/// State of the single ZIP entry currently open for writing.
struct ActiveEntry {
    /// Validated UTF-8 archive path.
    name: String,
    /// Compression method.
    method: Method,
    /// DOS modification time.
    dos_time: u16,
    /// DOS modification date.
    dos_date: u16,
    /// Byte offset where this entry's Local File Header started.
    local_header_offset: u64,
    /// Incremental CRC-32 over uncompressed bytes.
    crc: Crc,
    /// Uncompressed bytes fed so far.
    uncompressed_size: u64,
    /// Compressed bytes emitted so far.
    compressed_size: u64,
    /// Active store or raw-deflate encoder.
    encoder: EntryEncoder,
}

/// Constant-memory streaming ZIP writer with strict path safety and total byte-size enforcement.
pub struct StreamingZip {
    /// Destination upload stream.
    upload: Upload,
    /// Pending output bytes batched up to [`FLUSH_CHUNK_BYTES`].
    buf: Vec<u8>,
    /// Total ZIP bytes written so far (including buffered bytes in [`buf`](Self::buf)).
    bytes_written: u64,
    /// Hard cap on total ZIP output bytes.
    max_bytes: u64,
    /// Metadata for every finished entry, used to build the Central Directory.
    entries: Vec<CentralEntry>,
    /// Lowercased entry paths already written, blocking case-insensitive collisions on macOS/Windows.
    seen_paths: HashSet<String>,
    /// Entry currently being streamed, if one is open.
    active: Option<ActiveEntry>,
}

impl StreamingZip {
    /// Starts streaming a ZIP archive into `upload`, failing with [`ZipError::SizeLimitExceeded`]
    /// if total output would exceed `max_bytes`.
    #[must_use]
    pub fn new(upload: Upload, max_bytes: u64) -> Self {
        Self {
            upload,
            buf: Vec::with_capacity(FLUSH_CHUNK_BYTES),
            bytes_written: 0,
            max_bytes,
            entries: Vec::new(),
            seen_paths: HashSet::new(),
            active: None,
        }
    }

    /// Total compressed ZIP bytes written so far.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Opens a new ZIP entry at relative `path` with modification timestamp `modified` and
    /// compression `method`. Any previously open entry must be closed with
    /// [`finish_entry`](Self::finish_entry) first.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::SizeLimitExceeded`] when the header would cross `max_bytes`, or
    /// [`ZipError::Io`] when `path` is unsafe, duplicates an existing entry, or storage fails.
    pub async fn start_entry(&mut self, path: &str, modified: Timestamp, method: Method) -> Result<(), ZipError> {
        if self.active.is_some() {
            return Err(ZipError::Io(anyhow::anyhow!("previous ZIP entry was not finished")));
        }
        validate_entry_path(path)?;
        let lower = path.to_lowercase();
        if !self.seen_paths.insert(lower) {
            return Err(ZipError::Io(anyhow::anyhow!("duplicate ZIP entry path")));
        }
        let name_len = u16::try_from(path.len()).map_err(|_| ZipError::Io(anyhow::anyhow!("ZIP entry path too long")))?;
        let (dos_time, dos_date) = dos_date_time(modified);
        let local_header_offset = self.bytes_written;

        let mut header = [0u8; 30];
        header[0..4].copy_from_slice(&SIG_LOCAL_HEADER.to_le_bytes());
        header[4..6].copy_from_slice(&VERSION_DEFLATE.to_le_bytes());
        header[6..8].copy_from_slice(&FLAGS_STREAM_UTF8.to_le_bytes());
        header[8..10].copy_from_slice(&method.code().to_le_bytes());
        header[10..12].copy_from_slice(&dos_time.to_le_bytes());
        header[12..14].copy_from_slice(&dos_date.to_le_bytes());
        // CRC-32, compressed size, and uncompressed size are zero here; the Data Descriptor carries them.
        header[26..28].copy_from_slice(&name_len.to_le_bytes());
        header[28..30].copy_from_slice(&0u16.to_le_bytes());

        self.write_raw(&header).await?;
        self.write_raw(path.as_bytes()).await?;

        let encoder = match method {
            Method::Store => EntryEncoder::Store,
            Method::Deflate => {
                EntryEncoder::Deflate { compress: Compress::new(Compression::default(), false), scratch: vec![0u8; DEFLATE_BUF_BYTES] }
            }
        };
        self.active = Some(ActiveEntry {
            name: path.to_owned(),
            method,
            dos_time,
            dos_date,
            local_header_offset,
            crc: Crc::new(),
            uncompressed_size: 0,
            compressed_size: 0,
            encoder,
        });
        Ok(())
    }

    /// Streams `data` into the currently open ZIP entry.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::SizeLimitExceeded`] if the archive or single entry exceeds its size cap,
    /// or [`ZipError::Io`] on compression or storage failure.
    pub async fn write_entry_bytes(&mut self, data: &[u8]) -> Result<(), ZipError> {
        if data.is_empty() {
            return Ok(());
        }
        // Take `active` temporarily so `self.write_raw` can borrow `self` cleanly across `.await`.
        let mut entry = self.active.take().ok_or_else(|| ZipError::Io(anyhow::anyhow!("no open ZIP entry")))?;
        let result = self.feed_entry(&mut entry, data).await;
        self.active = Some(entry);
        result
    }

    /// Feeds `data` into `entry`'s CRC and encoder, streaming compressed output into `self`.
    async fn feed_entry(&mut self, entry: &mut ActiveEntry, data: &[u8]) -> Result<(), ZipError> {
        let next_uncompressed = entry.uncompressed_size.saturating_add(data.len() as u64);
        if next_uncompressed > MAX_SINGLE_ENTRY_BYTES {
            return Err(ZipError::SizeLimitExceeded);
        }
        entry.crc.update(data);
        entry.uncompressed_size = next_uncompressed;

        match &mut entry.encoder {
            EntryEncoder::Store => {
                entry.compressed_size = entry.compressed_size.saturating_add(data.len() as u64);
                if entry.compressed_size > MAX_SINGLE_ENTRY_BYTES {
                    return Err(ZipError::SizeLimitExceeded);
                }
                self.write_raw(data).await?;
            }
            EntryEncoder::Deflate { compress, scratch } => {
                let mut offset = 0;
                while offset < data.len() {
                    let before_in = compress.total_in();
                    let before_out = compress.total_out();
                    let status = compress
                        .compress(&data[offset..], scratch, FlushCompress::None)
                        .map_err(|e| ZipError::Io(anyhow::anyhow!("DEFLATE compression failed: {e}")))?;
                    let consumed = usize::try_from(compress.total_in() - before_in).unwrap_or(0);
                    let produced = usize::try_from(compress.total_out() - before_out).unwrap_or(0);
                    offset += consumed;
                    if produced > 0 {
                        entry.compressed_size = entry.compressed_size.saturating_add(produced as u64);
                        if entry.compressed_size > MAX_SINGLE_ENTRY_BYTES {
                            return Err(ZipError::SizeLimitExceeded);
                        }
                        self.write_raw(&scratch[..produced]).await?;
                    }
                    if consumed == 0 && produced == 0 && status == Status::BufError {
                        return Err(ZipError::Io(anyhow::anyhow!("DEFLATE compressor made no progress")));
                    }
                }
            }
        }
        Ok(())
    }

    /// Flushes the currently open entry, writes its Data Descriptor, and records it for the Central
    /// Directory.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::SizeLimitExceeded`] if flushing crosses `max_bytes`, or [`ZipError::Io`]
    /// on compression or storage failure.
    pub async fn finish_entry(&mut self) -> Result<(), ZipError> {
        let mut entry = self.active.take().ok_or_else(|| ZipError::Io(anyhow::anyhow!("no open ZIP entry to finish")))?;
        if let EntryEncoder::Deflate { compress, scratch } = &mut entry.encoder {
            loop {
                let before_out = compress.total_out();
                let status = compress
                    .compress(&[], scratch, FlushCompress::Finish)
                    .map_err(|e| ZipError::Io(anyhow::anyhow!("DEFLATE finish failed: {e}")))?;
                let produced = usize::try_from(compress.total_out() - before_out).unwrap_or(0);
                if produced > 0 {
                    entry.compressed_size = entry.compressed_size.saturating_add(produced as u64);
                    if entry.compressed_size > MAX_SINGLE_ENTRY_BYTES {
                        return Err(ZipError::SizeLimitExceeded);
                    }
                    self.write_raw(&scratch[..produced]).await?;
                }
                if status == Status::StreamEnd {
                    break;
                }
            }
        }

        let crc32 = entry.crc.sum();
        let comp_u32 = u32::try_from(entry.compressed_size).map_err(|_| ZipError::SizeLimitExceeded)?;
        let uncomp_u32 = u32::try_from(entry.uncompressed_size).map_err(|_| ZipError::SizeLimitExceeded)?;

        let mut descriptor = [0u8; 16];
        descriptor[0..4].copy_from_slice(&SIG_DATA_DESCRIPTOR.to_le_bytes());
        descriptor[4..8].copy_from_slice(&crc32.to_le_bytes());
        descriptor[8..12].copy_from_slice(&comp_u32.to_le_bytes());
        descriptor[12..16].copy_from_slice(&uncomp_u32.to_le_bytes());
        self.write_raw(&descriptor).await?;

        self.entries.push(CentralEntry {
            name: entry.name,
            method: entry.method,
            dos_time: entry.dos_time,
            dos_date: entry.dos_date,
            crc32,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            local_header_offset: entry.local_header_offset,
        });
        Ok(())
    }

    /// Convenience helper that writes one complete small buffer as a single ZIP entry.
    ///
    /// # Errors
    ///
    /// When opening, writing, or closing the entry fails.
    pub async fn write_small_entry(&mut self, path: &str, modified: Timestamp, method: Method, data: &[u8]) -> Result<(), ZipError> {
        self.start_entry(path, modified, method).await?;
        self.write_entry_bytes(data).await?;
        self.finish_entry().await
    }

    /// Writes the Central Directory (with ZIP64 records when needed), flushes all buffered bytes,
    /// publishes the upload, and returns the final archive size in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::SizeLimitExceeded`] if the Central Directory crosses `max_bytes`, or
    /// [`ZipError::Io`] if an entry is still open or storage fails.
    pub async fn finish(mut self) -> Result<u64, ZipError> {
        if self.active.is_some() {
            self.upload.abort().await;
            return Err(ZipError::Io(anyhow::anyhow!("cannot finish ZIP while an entry is still open")));
        }

        let cd_offset = self.bytes_written;
        // Take `entries` so we can call `self.write_raw` cleanly while iterating.
        let entries = std::mem::take(&mut self.entries);
        let entry_count = entries.len() as u64;

        for entry in &entries {
            let need_zip64_offset = entry.local_header_offset >= u64::from(u32::MAX);
            let need_zip64_comp = entry.compressed_size >= u64::from(u32::MAX);
            let need_zip64_uncomp = entry.uncompressed_size >= u64::from(u32::MAX);
            let need_zip64 = need_zip64_offset || need_zip64_comp || need_zip64_uncomp;

            let mut extra = Vec::new();
            if need_zip64 {
                let mut body = Vec::with_capacity(24);
                if need_zip64_uncomp {
                    body.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
                }
                if need_zip64_comp {
                    body.extend_from_slice(&entry.compressed_size.to_le_bytes());
                }
                if need_zip64_offset {
                    body.extend_from_slice(&entry.local_header_offset.to_le_bytes());
                }
                extra.extend_from_slice(&EXTRA_ZIP64.to_le_bytes());
                let body_len = u16::try_from(body.len()).unwrap_or(0);
                extra.extend_from_slice(&body_len.to_le_bytes());
                extra.extend_from_slice(&body);
            }

            let version_needed = if need_zip64 { VERSION_ZIP64 } else { VERSION_DEFLATE };
            let version_made_by = (3u16 << 8) | version_needed;
            let name_len = u16::try_from(entry.name.len()).map_err(|_| ZipError::Io(anyhow::anyhow!("ZIP entry path too long")))?;
            let extra_len = u16::try_from(extra.len()).unwrap_or(0);

            let mut hdr = [0u8; 46];
            hdr[0..4].copy_from_slice(&SIG_CENTRAL_HEADER.to_le_bytes());
            hdr[4..6].copy_from_slice(&version_made_by.to_le_bytes());
            hdr[6..8].copy_from_slice(&version_needed.to_le_bytes());
            hdr[8..10].copy_from_slice(&FLAGS_STREAM_UTF8.to_le_bytes());
            hdr[10..12].copy_from_slice(&entry.method.code().to_le_bytes());
            hdr[12..14].copy_from_slice(&entry.dos_time.to_le_bytes());
            hdr[14..16].copy_from_slice(&entry.dos_date.to_le_bytes());
            hdr[16..20].copy_from_slice(&entry.crc32.to_le_bytes());
            let comp_field = if need_zip64_comp { u32::MAX } else { entry.compressed_size as u32 };
            let uncomp_field = if need_zip64_uncomp { u32::MAX } else { entry.uncompressed_size as u32 };
            let offset_field = if need_zip64_offset { u32::MAX } else { entry.local_header_offset as u32 };
            hdr[20..24].copy_from_slice(&comp_field.to_le_bytes());
            hdr[24..28].copy_from_slice(&uncomp_field.to_le_bytes());
            hdr[28..30].copy_from_slice(&name_len.to_le_bytes());
            hdr[30..32].copy_from_slice(&extra_len.to_le_bytes());
            hdr[38..42].copy_from_slice(&UNIX_REGULAR_FILE.to_le_bytes());
            hdr[42..46].copy_from_slice(&offset_field.to_le_bytes());

            if let Err(err) = self.write_raw(&hdr).await {
                self.upload.abort().await;
                return Err(err);
            }
            if let Err(err) = self.write_raw(entry.name.as_bytes()).await {
                self.upload.abort().await;
                return Err(err);
            }
            if !extra.is_empty()
                && let Err(err) = self.write_raw(&extra).await
            {
                self.upload.abort().await;
                return Err(err);
            }
        }

        let cd_size = self.bytes_written - cd_offset;
        let need_zip64_eocd = entry_count >= u64::from(u16::MAX) || cd_size >= u64::from(u32::MAX) || cd_offset >= u64::from(u32::MAX);
        if need_zip64_eocd {
            let zip64_eocd_offset = self.bytes_written;
            let mut z64 = [0u8; 56];
            z64[0..4].copy_from_slice(&SIG_ZIP64_EOCD.to_le_bytes());
            z64[4..12].copy_from_slice(&44u64.to_le_bytes());
            z64[12..14].copy_from_slice(&((3u16 << 8) | VERSION_ZIP64).to_le_bytes());
            z64[14..16].copy_from_slice(&VERSION_ZIP64.to_le_bytes());
            // Disk numbers stay 0.
            z64[24..32].copy_from_slice(&entry_count.to_le_bytes());
            z64[32..40].copy_from_slice(&entry_count.to_le_bytes());
            z64[40..48].copy_from_slice(&cd_size.to_le_bytes());
            z64[48..56].copy_from_slice(&cd_offset.to_le_bytes());

            let mut loc = [0u8; 20];
            loc[0..4].copy_from_slice(&SIG_ZIP64_LOCATOR.to_le_bytes());
            loc[4..8].copy_from_slice(&0u32.to_le_bytes());
            loc[8..16].copy_from_slice(&zip64_eocd_offset.to_le_bytes());
            loc[16..20].copy_from_slice(&1u32.to_le_bytes());

            if let Err(err) = self.write_raw(&z64).await {
                self.upload.abort().await;
                return Err(err);
            }
            if let Err(err) = self.write_raw(&loc).await {
                self.upload.abort().await;
                return Err(err);
            }
        }

        let count_field = u16::try_from(entry_count).unwrap_or(u16::MAX);
        let cd_size_field = u32::try_from(cd_size).unwrap_or(u32::MAX);
        let cd_offset_field = u32::try_from(cd_offset).unwrap_or(u32::MAX);

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&SIG_EOCD.to_le_bytes());
        eocd[8..10].copy_from_slice(&count_field.to_le_bytes());
        eocd[10..12].copy_from_slice(&count_field.to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_size_field.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset_field.to_le_bytes());

        if let Err(err) = self.write_raw(&eocd).await {
            self.upload.abort().await;
            return Err(err);
        }
        if let Err(err) = self.flush_buf().await {
            self.upload.abort().await;
            return Err(err);
        }
        let total = self.bytes_written;
        self.upload.finish().await?;
        Ok(total)
    }

    /// Aborts the underlying upload without publishing any archive.
    pub async fn abort(self) {
        self.upload.abort().await;
    }

    /// Appends raw ZIP bytes to the output buffer, checking `max_bytes` and flushing in
    /// [`FLUSH_CHUNK_BYTES`] chunks.
    async fn write_raw(&mut self, bytes: &[u8]) -> Result<(), ZipError> {
        let next = self.bytes_written.checked_add(bytes.len() as u64).ok_or(ZipError::SizeLimitExceeded)?;
        if next > self.max_bytes {
            return Err(ZipError::SizeLimitExceeded);
        }
        self.bytes_written = next;
        self.buf.extend_from_slice(bytes);
        if self.buf.len() >= FLUSH_CHUNK_BYTES {
            self.flush_buf().await?;
        }
        Ok(())
    }

    /// Sends any buffered bytes to the underlying sink.
    async fn flush_buf(&mut self) -> Result<(), ZipError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        // Swap in a fresh buffer of the same capacity so `Bytes::from` hands off ownership without copying.
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(FLUSH_CHUNK_BYTES));
        self.upload.write(Bytes::from(chunk)).await?;
        Ok(())
    }
}

/// Validates that `path` is a safe relative ZIP entry path that cannot escape its archive root.
fn validate_entry_path(path: &str) -> Result<(), ZipError> {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err(ZipError::Io(anyhow::anyhow!("invalid ZIP entry path")));
    }
    if path.chars().any(char::is_control) {
        return Err(ZipError::Io(anyhow::anyhow!("control character in ZIP entry path")));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ZipError::Io(anyhow::anyhow!("unsafe segment in ZIP entry path")));
        }
    }
    Ok(())
}

/// Converts a UTC [`Timestamp`] into MS-DOS `(time, date)` fields used in ZIP headers.
fn dos_date_time(ts: Timestamp) -> (u16, u16) {
    let dt = TimeZone::UTC.to_datetime(ts);
    let year = dt.year().clamp(1980, 2107);
    let month = u16::try_from(dt.month()).unwrap_or(1);
    let day = u16::try_from(dt.day()).unwrap_or(1);
    let hour = u16::try_from(dt.hour()).unwrap_or(0);
    let minute = u16::try_from(dt.minute()).unwrap_or(0);
    let second = u16::try_from(dt.second()).unwrap_or(0);
    let dos_time = (hour << 11) | (minute << 5) | (second / 2);
    let dos_date = (u16::try_from(year - 1980).unwrap_or(0) << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

/// Reads and verifies every entry in a ZIP archive (supporting STORE, DEFLATE, Data Descriptors,
/// and ZIP64), returning a sorted map of entry paths to their uncompressed bytes.
///
/// Exposed for integration tests inspecting generated export archives.
///
/// # Errors
///
/// When the archive is truncated, malformed, fails CRC-32 verification, or contains duplicate paths.
pub fn read_zip(bytes: &[u8]) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    let eocd_pos = find_eocd(bytes).context("missing ZIP End of Central Directory")?;
    let mut entry_count = u64::from(read_u16(bytes, eocd_pos + 10)?);
    let mut cd_size = u64::from(read_u32(bytes, eocd_pos + 12)?);
    let mut cd_offset = u64::from(read_u32(bytes, eocd_pos + 16)?);

    if eocd_pos >= 20 && read_u32(bytes, eocd_pos - 20)? == SIG_ZIP64_LOCATOR {
        let z64_offset = usize::try_from(read_u64(bytes, eocd_pos - 12)?).context("ZIP64 EOCD offset overflow")?;
        anyhow::ensure!(read_u32(bytes, z64_offset)? == SIG_ZIP64_EOCD, "invalid ZIP64 EOCD signature");
        entry_count = read_u64(bytes, z64_offset + 32)?;
        cd_size = read_u64(bytes, z64_offset + 40)?;
        cd_offset = read_u64(bytes, z64_offset + 48)?;
    }

    let cd_start = usize::try_from(cd_offset).context("central directory offset overflow")?;
    let cd_end = cd_start
        .checked_add(usize::try_from(cd_size).context("central directory size overflow")?)
        .context("central directory end overflow")?;
    anyhow::ensure!(cd_end <= bytes.len(), "central directory extends past end of archive");

    let mut out = BTreeMap::new();
    let mut cursor = cd_start;
    for _ in 0..entry_count {
        anyhow::ensure!(cursor + 46 <= cd_end, "truncated central directory header");
        anyhow::ensure!(read_u32(bytes, cursor)? == SIG_CENTRAL_HEADER, "invalid central directory signature");
        let flags = read_u16(bytes, cursor + 8)?;
        let method = read_u16(bytes, cursor + 10)?;
        let expected_crc = read_u32(bytes, cursor + 16)?;
        let mut comp_size = u64::from(read_u32(bytes, cursor + 20)?);
        let mut uncomp_size = u64::from(read_u32(bytes, cursor + 24)?);
        let name_len = usize::from(read_u16(bytes, cursor + 28)?);
        let extra_len = usize::from(read_u16(bytes, cursor + 30)?);
        let comment_len = usize::from(read_u16(bytes, cursor + 32)?);
        let mut local_offset = u64::from(read_u32(bytes, cursor + 42)?);

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let extra_end = name_end + extra_len;
        let next = extra_end + comment_len;
        anyhow::ensure!(next <= cd_end, "truncated central directory variable fields");

        let name = std::str::from_utf8(&bytes[name_start..name_end]).context("non-UTF-8 ZIP entry path")?.to_owned();
        if extra_len > 0 {
            parse_zip64_extra(&bytes[name_end..extra_end], &mut uncomp_size, &mut comp_size, &mut local_offset)?;
        }

        let lh = usize::try_from(local_offset).context("local header offset overflow")?;
        anyhow::ensure!(lh + 30 <= bytes.len(), "truncated local file header");
        anyhow::ensure!(read_u32(bytes, lh)? == SIG_LOCAL_HEADER, "invalid local file header signature");
        let lh_name_len = usize::from(read_u16(bytes, lh + 26)?);
        let lh_extra_len = usize::from(read_u16(bytes, lh + 28)?);
        let data_start = lh + 30 + lh_name_len + lh_extra_len;
        let data_end =
            data_start.checked_add(usize::try_from(comp_size).context("compressed size overflow")?).context("data end overflow")?;
        anyhow::ensure!(data_end <= bytes.len(), "truncated entry data");

        if (flags & 0x0008) != 0 && data_end + 16 <= bytes.len() && read_u32(bytes, data_end)? == SIG_DATA_DESCRIPTOR {
            anyhow::ensure!(read_u32(bytes, data_end + 4)? == expected_crc, "data descriptor CRC mismatch for {name}");
        }

        let raw = &bytes[data_start..data_end];
        let payload = match method {
            0 => raw.to_vec(),
            8 => {
                let mut decoder = DeflateDecoder::new(raw);
                let mut inflated = Vec::new();
                decoder.read_to_end(&mut inflated).with_context(|| format!("DEFLATE decode failed for {name}"))?;
                inflated
            }
            other => anyhow::bail!("unsupported ZIP compression method {other} for {name}"),
        };
        anyhow::ensure!(payload.len() as u64 == uncomp_size, "uncompressed size mismatch for {name}");
        let mut crc = Crc::new();
        crc.update(&payload);
        anyhow::ensure!(crc.sum() == expected_crc, "CRC-32 mismatch for {name}");
        anyhow::ensure!(out.insert(name.clone(), payload).is_none(), "duplicate ZIP entry {name}");

        cursor = next;
    }
    Ok(out)
}

/// Scans backwards from the end of `bytes` for the End of Central Directory signature.
fn find_eocd(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 22 {
        return None;
    }
    let min_pos = bytes.len().saturating_sub(22 + usize::from(u16::MAX));
    (min_pos..=bytes.len() - 22).rev().find(|&pos| bytes[pos..pos + 4] == SIG_EOCD.to_le_bytes())
}

/// Applies any ZIP64 extra field overrides to `uncomp_size`, `comp_size`, and `local_offset`.
fn parse_zip64_extra(extra: &[u8], uncomp_size: &mut u64, comp_size: &mut u64, local_offset: &mut u64) -> anyhow::Result<()> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let id = read_u16(extra, pos)?;
        let len = usize::from(read_u16(extra, pos + 2)?);
        pos += 4;
        anyhow::ensure!(pos + len <= extra.len(), "truncated ZIP extra field");
        if id == EXTRA_ZIP64 {
            let mut field_pos = pos;
            if *uncomp_size == u64::from(u32::MAX) {
                *uncomp_size = read_u64(extra, field_pos)?;
                field_pos += 8;
            }
            if *comp_size == u64::from(u32::MAX) {
                *comp_size = read_u64(extra, field_pos)?;
                field_pos += 8;
            }
            if *local_offset == u64::from(u32::MAX) {
                *local_offset = read_u64(extra, field_pos)?;
            }
            return Ok(());
        }
        pos += len;
    }
    Ok(())
}

/// Reads a little-endian `u16` at `offset` from `bytes`.
fn read_u16(bytes: &[u8], offset: usize) -> anyhow::Result<u16> {
    let slice = bytes.get(offset..offset + 2).context("unexpected end of ZIP")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Reads a little-endian `u32` at `offset` from `bytes`.
fn read_u32(bytes: &[u8], offset: usize) -> anyhow::Result<u32> {
    let slice = bytes.get(offset..offset + 4).context("unexpected end of ZIP")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a little-endian `u64` at `offset` from `bytes`.
fn read_u64(bytes: &[u8], offset: usize) -> anyhow::Result<u64> {
    let slice = bytes.get(offset..offset + 8).context("unexpected end of ZIP")?;
    Ok(u64::from_le_bytes([slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7]]))
}

#[cfg(test)]
mod tests {
    //! Unit tests for streaming ZIP writing, DEFLATE/STORE round-tripping, path safety, and limits.

    use super::*;

    /// Writes STORE and DEFLATE entries across chunk boundaries and verifies CRC-32 and UTF-8 paths.
    #[tokio::test]
    async fn streams_deflate_and_store_entries_and_round_trips() {
        let storage = crate::storage::Storage::memory();
        let upload = storage.start_upload("exports/aa/test.zip").unwrap();
        let mut zip = StreamingZip::new(upload, 10 * 1024 * 1024);
        let ts = Timestamp::from_second(1_766_100_000).unwrap();

        let big_json = "{\"text\":\"hello world\"}\n".repeat(10_000);
        zip.start_entry("équipe/2026-12-19.json", ts, Method::Deflate).await.unwrap();
        for chunk in big_json.as_bytes().chunks(4096) {
            zip.write_entry_bytes(chunk).await.unwrap();
        }
        zip.finish_entry().await.unwrap();

        let binary: Vec<u8> = (0u8..=255).cycle().take(150_000).collect();
        zip.write_small_entry("files/abc/blob.bin", ts, Method::Store, &binary).await.unwrap();
        zip.write_small_entry("empty.json", ts, Method::Deflate, b"[]").await.unwrap();

        let size = zip.finish().await.unwrap();
        let bytes = storage.get_bytes("exports/aa/test.zip").await.unwrap().unwrap();
        assert_eq!(bytes.len() as u64, size);

        let entries = read_zip(&bytes).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries["équipe/2026-12-19.json"], big_json.as_bytes());
        assert_eq!(entries["files/abc/blob.bin"], binary);
        assert_eq!(entries["empty.json"], b"[]");
    }

    /// Refuses escaping, absolute, backslash, control-character, and case-colliding paths.
    #[tokio::test]
    async fn rejects_unsafe_and_duplicate_paths() {
        let storage = crate::storage::Storage::memory();
        let upload = storage.start_upload("exports/bb/bad.zip").unwrap();
        let mut zip = StreamingZip::new(upload, 1024 * 1024);
        let ts = Timestamp::UNIX_EPOCH;

        for bad in ["", "/abs.json", "../escape.json", "dir/../escape.json", "dir\\sub.json", "a//b.json", "a\0b.json", "dir/"] {
            assert!(zip.start_entry(bad, ts, Method::Store).await.is_err(), "{bad:?} should be rejected");
        }
        zip.write_small_entry("General/2026-01-01.json", ts, Method::Deflate, b"[]").await.unwrap();
        assert!(zip.start_entry("general/2026-01-01.json", ts, Method::Deflate).await.is_err());
        zip.abort().await;
    }

    /// Enforces `max_bytes` cleanly without panicking.
    #[tokio::test]
    async fn enforces_max_bytes_limit() {
        let storage = crate::storage::Storage::memory();
        let upload = storage.start_upload("exports/cc/cap.zip").unwrap();
        let mut zip = StreamingZip::new(upload, 512);
        let ts = Timestamp::UNIX_EPOCH;
        zip.start_entry("files/id/big.bin", ts, Method::Store).await.unwrap();
        let err = zip.write_entry_bytes(&vec![42u8; 1024]).await.unwrap_err();
        assert!(matches!(err, ZipError::SizeLimitExceeded));
        zip.abort().await;
    }

    /// Verifies DOS date and time clamping for timestamps before 1980.
    #[test]
    fn dos_date_time_clamps_pre_1980_and_encodes_utc() {
        let (time, date) = dos_date_time(Timestamp::UNIX_EPOCH);
        assert_eq!(time, 0);
        // 1980-01-01 = ((0 << 9) | (1 << 5) | 1) = 0x0021
        assert_eq!(date, 0x0021);
    }
}
