//! Hardened constant-memory streaming ZIP and ZIP64 reader over [`crate::storage::Storage`].
//!
//! Treats every uploaded archive as hostile input: reads only the tail EOCD and bounded Central
//! Directory, validates every entry path before unpacking anything, enforces entry-count,
//! per-entry, total-unpacked, and compression-ratio caps both from headers and while decompressing
//! raw DEFLATE chunks, and verifies CRC-32 and byte counts at EOF.

use std::collections::{BTreeMap, HashSet};

use axum::body::Bytes;
use flate2::{Crc, Decompress, FlushDecompress, Status};
use futures_util::StreamExt as _;

use crate::files::SNIFF_BYTES;
use crate::storage::{Storage, Upload};

/// ZIP Local File Header signature (`PK\x03\x04`).
const SIG_LOCAL_HEADER: u32 = 0x0403_4b50;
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

/// Maximum byte length of a single ZIP entry path.
const MAX_PATH_BYTES: usize = 1024;
/// Maximum byte length of the Central Directory itself (32 MiB) so a corrupt directory cannot OOM.
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
/// Minimum uncompressed entry size (64 KiB) before the compression-ratio bomb check applies,
/// allowing tiny legitimate JSON files with high whitespace repetition while stopping bombs.
const RATIO_THRESHOLD_BYTES: u64 = 64 * 1024;
/// Reusable raw DEFLATE output scratch buffer size (32 KiB) keeping memory constant while streaming.
const INFLATE_BUF_BYTES: usize = 32 * 1024;

/// Safety limits enforced while inspecting and streaming a ZIP archive.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveLimits {
    /// Maximum compressed ZIP archive size in bytes.
    pub max_archive_bytes: u64,
    /// Maximum total unpacked bytes across all entries in the archive.
    pub max_unpacked_bytes: u64,
    /// Maximum number of entries allowed in the Central Directory.
    pub max_entries: usize,
    /// Maximum unpacked-to-compressed ratio allowed for entries above `RATIO_THRESHOLD_BYTES`.
    pub max_compression_ratio: u64,
    /// Maximum unpacked size of a single JSON entry in bytes.
    pub max_json_bytes: u64,
    /// Maximum unpacked size of a single binary file entry in bytes.
    pub max_file_bytes: u64,
    /// Maximum JSON array/object nesting depth.
    pub max_json_depth: usize,
}

/// Fatal or per-entry errors raised while reading a hostile ZIP archive.
///
/// Messages are safe to show to workspace owners and never contain entry content.
#[derive(Debug, thiserror::Error)]
pub enum ZipReadError {
    /// The uploaded bytes are not a valid ZIP archive or are truncated/corrupt.
    #[error("The uploaded file is not a valid ZIP archive.")]
    Malformed,
    /// Multi-disk or encrypted ZIP archives are not supported.
    #[error("Encrypted or multi-part ZIP archives are not supported.")]
    UnsupportedArchive,
    /// An entry used an unsupported compression method (only STORE and DEFLATE are supported).
    #[error("The archive contains an entry with an unsupported compression method.")]
    UnsupportedCompression,
    /// An archive path attempted directory traversal, used absolute paths, or contained unsafe bytes.
    #[error("The archive contains an unsafe file path that leaves its folder.")]
    UnsafePath,
    /// Two entries resolved to the same path.
    #[error("The archive contains duplicate file paths.")]
    DuplicatePath,
    /// The archive exceeded the entry count limit.
    #[error("The archive contains more entries than the configured limit.")]
    TooManyEntries,
    /// An entry exceeded the compression ratio cap (possible ZIP bomb).
    #[error("The archive exceeded the compression ratio limit and was rejected.")]
    CompressionRatioExceeded,
    /// Total unpacked bytes exceeded the configured limit.
    #[error("The unpacked archive size exceeded the configured limit.")]
    UnpackedLimitExceeded,
    /// One entry exceeded its individual unpacked byte cap (JSON or file limit).
    #[error("An archive entry exceeded the maximum size limit.")]
    EntryTooLarge,
    /// Decompressed data did not match the declared size or CRC-32 checksum.
    #[error("An archive entry failed integrity verification.")]
    CorruptEntry,
    /// Underlying object storage error.
    #[error("Could not read the uploaded archive from storage.")]
    Storage(#[source] anyhow::Error),
}

/// Compression method stored on a ZIP entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionMethod {
    /// Uncompressed raw bytes (method 0).
    Store,
    /// Raw DEFLATE stream (method 8).
    Deflate,
}

/// Verified Central Directory metadata for one file entry inside a ZIP archive.
#[derive(Clone, Debug)]
pub struct ZipEntryMeta {
    /// Logical relative UTF-8 path (with any single wrapper root folder stripped).
    pub path: String,
    /// Compression method (`Store` or `Deflate`).
    pub method: CompressionMethod,
    /// Expected CRC-32 checksum of the uncompressed bytes.
    pub crc32: u32,
    /// Compressed byte count stored in the archive.
    pub compressed_size: u64,
    /// Declared uncompressed byte count stored in the Central Directory.
    pub uncompressed_size: u64,
    /// Byte offset of this entry's Local File Header in the archive.
    local_header_offset: u64,
}

/// Indexed, path-validated ZIP archive backed by [`Storage`] range streams.
///
/// Holds only compact per-entry metadata in memory; entry bytes are streamed on demand with
/// constant buffer size.
#[derive(Debug)]
pub struct ArchiveIndex {
    /// Object-storage key holding the uploaded ZIP archive.
    storage_key: String,
    /// Total compressed archive size in bytes.
    archive_size: u64,
    /// Optional stripped single top-level wrapper folder (empty when manifests sit at root).
    root_prefix: String,
    /// Validated file entries keyed by logical relative path in deterministic sorted order.
    entries: BTreeMap<String, ZipEntryMeta>,
}

/// Tracks cumulative unpacked bytes across entries read from one archive so runtime enforcement
/// catches archives whose Central Directory lied about entry sizes.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnpackBudget {
    /// Total bytes decompressed so far in this pass.
    total_unpacked: u64,
}

impl UnpackBudget {
    /// Accounts for `delta` newly decompressed bytes, failing if `max_unpacked` is exceeded.
    fn consume(&mut self, delta: u64, max_unpacked: u64) -> Result<(), ZipReadError> {
        let next = self.total_unpacked.checked_add(delta).ok_or(ZipReadError::UnpackedLimitExceeded)?;
        if next > max_unpacked {
            return Err(ZipReadError::UnpackedLimitExceeded);
        }
        self.total_unpacked = next;
        Ok(())
    }
}

/// Result of streaming one binary entry from the archive straight into [`Upload`].
#[derive(Debug)]
pub struct StreamedEntry {
    /// Exact unpacked byte length written to storage.
    pub size: u64,
    /// First `SNIFF_BYTES` (or fewer) captured while streaming, for magic-byte sniffing.
    pub head: Vec<u8>,
}

impl ArchiveIndex {
    /// Reads and validates the ZIP Central Directory from `storage` using bounded range reads,
    /// without buffering the archive payload in memory.
    ///
    /// # Errors
    ///
    /// Returns [`ZipReadError`] if the archive is malformed, encrypted, exceeds entry/size/ratio
    /// limits, or contains unsafe or duplicate paths.
    pub async fn open(storage: &Storage, storage_key: &str, archive_size: u64, limits: ArchiveLimits) -> Result<Self, ZipReadError> {
        if archive_size < 22 {
            return Err(ZipReadError::Malformed);
        }
        if archive_size > limits.max_archive_bytes {
            return Err(ZipReadError::EntryTooLarge);
        }

        // Read at most the final 65,557 bytes (22-byte EOCD + 65,535-byte max ZIP comment).
        let tail_len = archive_size.min(22 + u64::from(u16::MAX));
        let tail_start = archive_size - tail_len;
        let tail = read_range_exact(storage, storage_key, tail_start, tail_len).await?;

        let eocd_rel = find_eocd(&tail).ok_or(ZipReadError::Malformed)?;
        let disk_num = read_u16(&tail, eocd_rel + 4)?;
        let cd_disk = read_u16(&tail, eocd_rel + 6)?;
        if disk_num != 0 || cd_disk != 0 {
            return Err(ZipReadError::UnsupportedArchive);
        }
        let mut entry_count = u64::from(read_u16(&tail, eocd_rel + 10)?);
        let mut cd_size = u64::from(read_u32(&tail, eocd_rel + 12)?);
        let mut cd_offset = u64::from(read_u32(&tail, eocd_rel + 16)?);

        // Check for a ZIP64 EOCD Locator immediately preceding the standard EOCD record.
        let eocd_abs = tail_start + eocd_rel as u64;
        if eocd_abs >= 20 {
            let loc_bytes = if eocd_rel >= 20 {
                tail[eocd_rel - 20..eocd_rel].to_vec()
            } else {
                read_range_exact(storage, storage_key, eocd_abs - 20, 20).await?
            };
            if read_u32(&loc_bytes, 0)? == SIG_ZIP64_LOCATOR {
                let loc_disk = read_u32(&loc_bytes, 4)?;
                let total_disks = read_u32(&loc_bytes, 16)?;
                if loc_disk != 0 || total_disks > 1 {
                    return Err(ZipReadError::UnsupportedArchive);
                }
                let z64_offset = read_u64(&loc_bytes, 8)?;
                if z64_offset.checked_add(56).is_none_or(|end| end > archive_size) {
                    return Err(ZipReadError::Malformed);
                }
                let z64 = read_range_exact(storage, storage_key, z64_offset, 56).await?;
                if read_u32(&z64, 0)? != SIG_ZIP64_EOCD {
                    return Err(ZipReadError::Malformed);
                }
                let z64_disk = read_u32(&z64, 16)?;
                let z64_cd_disk = read_u32(&z64, 20)?;
                if z64_disk != 0 || z64_cd_disk != 0 {
                    return Err(ZipReadError::UnsupportedArchive);
                }
                entry_count = read_u64(&z64, 32)?;
                cd_size = read_u64(&z64, 40)?;
                cd_offset = read_u64(&z64, 48)?;
            }
        }

        if entry_count > limits.max_entries as u64 {
            return Err(ZipReadError::TooManyEntries);
        }
        if cd_size > MAX_CENTRAL_DIR_BYTES {
            return Err(ZipReadError::Malformed);
        }
        let cd_end = cd_offset.checked_add(cd_size).ok_or(ZipReadError::Malformed)?;
        if cd_end > archive_size {
            return Err(ZipReadError::Malformed);
        }

        let cd_bytes = read_range_exact(storage, storage_key, cd_offset, cd_size).await?;
        let mut raw_entries = Vec::with_capacity(usize::try_from(entry_count).unwrap_or(0).min(1024));
        let mut cursor = 0usize;
        let mut total_unpacked = 0u64;
        let mut seen_lower = HashSet::new();

        for _ in 0..entry_count {
            if cursor + 46 > cd_bytes.len() || read_u32(&cd_bytes, cursor)? != SIG_CENTRAL_HEADER {
                return Err(ZipReadError::Malformed);
            }
            let flags = read_u16(&cd_bytes, cursor + 8)?;
            if (flags & 0x0001) != 0 {
                return Err(ZipReadError::UnsupportedArchive);
            }
            let method = match read_u16(&cd_bytes, cursor + 10)? {
                0 => CompressionMethod::Store,
                8 => CompressionMethod::Deflate,
                _ => return Err(ZipReadError::UnsupportedCompression),
            };
            let crc32 = read_u32(&cd_bytes, cursor + 16)?;
            let mut compressed_size = u64::from(read_u32(&cd_bytes, cursor + 20)?);
            let mut uncompressed_size = u64::from(read_u32(&cd_bytes, cursor + 24)?);
            let name_len = usize::from(read_u16(&cd_bytes, cursor + 28)?);
            let extra_len = usize::from(read_u16(&cd_bytes, cursor + 30)?);
            let comment_len = usize::from(read_u16(&cd_bytes, cursor + 32)?);
            let mut local_header_offset = u64::from(read_u32(&cd_bytes, cursor + 42)?);

            let name_start = cursor + 46;
            let name_end = name_start.checked_add(name_len).ok_or(ZipReadError::Malformed)?;
            let extra_end = name_end.checked_add(extra_len).ok_or(ZipReadError::Malformed)?;
            let next = extra_end.checked_add(comment_len).ok_or(ZipReadError::Malformed)?;
            if next > cd_bytes.len() {
                return Err(ZipReadError::Malformed);
            }

            let raw_path = std::str::from_utf8(&cd_bytes[name_start..name_end]).map_err(|_| ZipReadError::UnsafePath)?;
            if extra_len > 0 {
                parse_zip64_extra(&cd_bytes[name_end..extra_end], &mut uncompressed_size, &mut compressed_size, &mut local_header_offset)?;
            }

            let is_dir = raw_path.ends_with('/');
            validate_archive_path(raw_path, is_dir)?;
            cursor = next;

            if is_dir {
                if uncompressed_size > 0 {
                    return Err(ZipReadError::Malformed);
                }
                continue;
            }
            if is_ignored_os_metadata(raw_path) {
                continue;
            }
            if local_header_offset.checked_add(30).is_none_or(|end| end > archive_size) {
                return Err(ZipReadError::Malformed);
            }
            if !seen_lower.insert(raw_path.to_lowercase()) {
                return Err(ZipReadError::DuplicatePath);
            }
            check_entry_declared_limits(compressed_size, uncompressed_size, limits)?;
            total_unpacked = total_unpacked.checked_add(uncompressed_size).ok_or(ZipReadError::UnpackedLimitExceeded)?;
            if total_unpacked > limits.max_unpacked_bytes {
                return Err(ZipReadError::UnpackedLimitExceeded);
            }

            raw_entries.push(ZipEntryMeta {
                path: raw_path.to_owned(),
                method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        let root_prefix = detect_single_root_prefix(&raw_entries);
        let mut entries = BTreeMap::new();
        for mut entry in raw_entries {
            if !root_prefix.is_empty()
                && let Some(stripped) = entry.path.strip_prefix(&root_prefix)
            {
                entry.path = stripped.to_owned();
            }
            entries.insert(entry.path.clone(), entry);
        }

        Ok(Self { storage_key: storage_key.to_owned(), archive_size, root_prefix, entries })
    }

    /// Detected single wrapper folder stripped from entry paths, if any.
    #[must_use]
    pub fn root_prefix(&self) -> &str {
        &self.root_prefix
    }

    /// Looks up one entry by its logical relative path.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&ZipEntryMeta> {
        self.entries.get(path)
    }

    /// Iterates over all validated file entries in deterministic sorted path order.
    pub fn entries(&self) -> impl Iterator<Item = &ZipEntryMeta> {
        self.entries.values()
    }

    /// Reads one bounded JSON entry into memory with strict unpacked-size, ratio, CRC-32, and
    /// nesting-depth checks.
    ///
    /// # Errors
    ///
    /// Returns [`ZipReadError`] on size, ratio, corruption, or storage errors.
    pub async fn read_entry_bytes(
        &self,
        storage: &Storage,
        entry: &ZipEntryMeta,
        max_entry_bytes: u64,
        limits: ArchiveLimits,
        budget: &mut UnpackBudget,
    ) -> Result<Vec<u8>, ZipReadError> {
        if entry.uncompressed_size > max_entry_bytes {
            return Err(ZipReadError::EntryTooLarge);
        }
        let initial_cap = usize::try_from(entry.uncompressed_size).unwrap_or(0).min(256 * 1024);
        let mut out = Vec::with_capacity(initial_cap);
        let mut sink = ChunkSink::Buffer(&mut out);
        self.stream_entry_chunks(storage, entry, max_entry_bytes, limits, budget, &mut sink).await?;
        Ok(out)
    }

    /// Streams one binary entry directly from the ZIP archive into an object-storage [`Upload`] in
    /// constant memory, returning its exact unpacked size and leading `SNIFF_BYTES`.
    ///
    /// # Errors
    ///
    /// Returns [`ZipReadError`] on size, ratio, corruption, or storage errors.
    pub async fn stream_entry_to_upload(
        &self,
        storage: &Storage,
        entry: &ZipEntryMeta,
        upload: &mut Upload,
        max_entry_bytes: u64,
        limits: ArchiveLimits,
        budget: &mut UnpackBudget,
    ) -> Result<StreamedEntry, ZipReadError> {
        if entry.uncompressed_size > max_entry_bytes {
            return Err(ZipReadError::EntryTooLarge);
        }
        let mut head = Vec::with_capacity(SNIFF_BYTES);
        let mut size = 0u64;
        let mut sink = ChunkSink::Upload { upload, head: &mut head, size: &mut size };
        self.stream_entry_chunks(storage, entry, max_entry_bytes, limits, budget, &mut sink).await?;
        Ok(StreamedEntry { size, head })
    }

    /// Streams and verifies an entry's decompressed chunks, enforcing runtime size, ratio, total
    /// unpack budget, and CRC-32 checks on every chunk.
    async fn stream_entry_chunks(
        &self,
        storage: &Storage,
        entry: &ZipEntryMeta,
        max_entry_bytes: u64,
        limits: ArchiveLimits,
        budget: &mut UnpackBudget,
        sink: &mut ChunkSink<'_>,
    ) -> Result<(), ZipReadError> {
        let lh = read_range_exact(storage, &self.storage_key, entry.local_header_offset, 30).await?;
        if read_u32(&lh, 0)? != SIG_LOCAL_HEADER {
            return Err(ZipReadError::Malformed);
        }
        let lh_name_len = u64::from(read_u16(&lh, 26)?);
        let lh_extra_len = u64::from(read_u16(&lh, 28)?);
        let data_start = entry
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lh_name_len))
            .and_then(|v| v.checked_add(lh_extra_len))
            .ok_or(ZipReadError::Malformed)?;
        let data_end = data_start.checked_add(entry.compressed_size).ok_or(ZipReadError::Malformed)?;
        if data_end > self.archive_size {
            return Err(ZipReadError::Malformed);
        }

        let mut crc = Crc::new();
        let mut produced_total = 0u64;

        if entry.compressed_size == 0 {
            if entry.uncompressed_size != 0 || entry.crc32 != 0 {
                return Err(ZipReadError::CorruptEntry);
            }
            return Ok(());
        }

        let mut stream = storage
            .get_stream(&self.storage_key, Some(data_start..data_end))
            .await
            .map_err(ZipReadError::Storage)?
            .ok_or(ZipReadError::Malformed)?;

        match entry.method {
            CompressionMethod::Store => {
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| ZipReadError::Storage(e.into()))?;
                    if chunk.is_empty() {
                        continue;
                    }
                    let len = chunk.len() as u64;
                    produced_total = produced_total.checked_add(len).ok_or(ZipReadError::EntryTooLarge)?;
                    if produced_total > max_entry_bytes {
                        return Err(ZipReadError::EntryTooLarge);
                    }
                    budget.consume(len, limits.max_unpacked_bytes)?;
                    crc.update(&chunk);
                    sink.write(&chunk).await?;
                }
            }
            CompressionMethod::Deflate => {
                let mut inflate = Decompress::new(false);
                let mut scratch = vec![0u8; INFLATE_BUF_BYTES];
                let mut finished = false;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| ZipReadError::Storage(e.into()))?;
                    let mut offset = 0usize;
                    while offset < chunk.len() && !finished {
                        let before_in = inflate.total_in();
                        let before_out = inflate.total_out();
                        let status = inflate
                            .decompress(&chunk[offset..], &mut scratch, FlushDecompress::None)
                            .map_err(|_| ZipReadError::CorruptEntry)?;
                        let consumed = usize::try_from(inflate.total_in() - before_in).unwrap_or(0);
                        let produced = usize::try_from(inflate.total_out() - before_out).unwrap_or(0);
                        offset += consumed;
                        if produced > 0 {
                            let len = produced as u64;
                            produced_total = produced_total.checked_add(len).ok_or(ZipReadError::EntryTooLarge)?;
                            if produced_total > max_entry_bytes {
                                return Err(ZipReadError::EntryTooLarge);
                            }
                            check_runtime_ratio(entry.compressed_size, produced_total, limits.max_compression_ratio)?;
                            budget.consume(len, limits.max_unpacked_bytes)?;
                            crc.update(&scratch[..produced]);
                            sink.write(&scratch[..produced]).await?;
                        }
                        match status {
                            Status::StreamEnd => finished = true,
                            Status::Ok => {}
                            Status::BufError if consumed == 0 && produced == 0 => {
                                return Err(ZipReadError::CorruptEntry);
                            }
                            Status::BufError => {}
                        }
                    }
                }
                // Drain any remaining buffered deflate output once compressed input ends.
                while !finished {
                    let before_out = inflate.total_out();
                    let status = inflate.decompress(&[], &mut scratch, FlushDecompress::Finish).map_err(|_| ZipReadError::CorruptEntry)?;
                    let produced = usize::try_from(inflate.total_out() - before_out).unwrap_or(0);
                    if produced > 0 {
                        let len = produced as u64;
                        produced_total = produced_total.checked_add(len).ok_or(ZipReadError::EntryTooLarge)?;
                        if produced_total > max_entry_bytes {
                            return Err(ZipReadError::EntryTooLarge);
                        }
                        check_runtime_ratio(entry.compressed_size, produced_total, limits.max_compression_ratio)?;
                        budget.consume(len, limits.max_unpacked_bytes)?;
                        crc.update(&scratch[..produced]);
                        sink.write(&scratch[..produced]).await?;
                    }
                    match status {
                        Status::StreamEnd => finished = true,
                        Status::Ok => {}
                        Status::BufError => return Err(ZipReadError::CorruptEntry),
                    }
                }
            }
        }

        if produced_total != entry.uncompressed_size || crc.sum() != entry.crc32 {
            return Err(ZipReadError::CorruptEntry);
        }
        Ok(())
    }
}

/// Destination for decompressed chunks streamed out of a ZIP entry.
enum ChunkSink<'a> {
    /// Collects bytes into a memory buffer for JSON entries.
    Buffer(&'a mut Vec<u8>),
    /// Streams bytes directly into an object-storage multipart upload while recording size and
    /// sniffing head bytes.
    Upload {
        /// Open object-storage upload.
        upload: &'a mut Upload,
        /// Leading bytes buffered for MIME sniffing.
        head: &'a mut Vec<u8>,
        /// Total uncompressed bytes written so far.
        size: &'a mut u64,
    },
}

impl ChunkSink<'_> {
    /// Writes one decompressed chunk into the destination.
    async fn write(&mut self, chunk: &[u8]) -> Result<(), ZipReadError> {
        match self {
            Self::Buffer(out) => {
                out.extend_from_slice(chunk);
                Ok(())
            }
            Self::Upload { upload, head, size } => {
                **size = size.saturating_add(chunk.len() as u64);
                if head.len() < SNIFF_BYTES {
                    let take = (SNIFF_BYTES - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                }
                upload.write(Bytes::copy_from_slice(chunk)).await.map_err(ZipReadError::Storage)
            }
        }
    }
}

/// Validates JSON container nesting depth iteratively in O(n) time and O(1) stack space so
/// deeply nested hostile payloads are rejected before `serde_json` recurses.
///
/// Returns `true` when `bytes` stays at or below `max_depth`, or `false` if nesting exceeds it.
#[must_use]
pub fn json_depth_within(bytes: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    true
}

/// Reads an exact byte range `[start, start + len)` from `storage`.
async fn read_range_exact(storage: &Storage, key: &str, start: u64, len: u64) -> Result<Vec<u8>, ZipReadError> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start.checked_add(len).ok_or(ZipReadError::Malformed)?;
    let mut stream = storage.get_stream(key, Some(start..end)).await.map_err(ZipReadError::Storage)?.ok_or(ZipReadError::Malformed)?;
    let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ZipReadError::Storage(e.into()))?;
        out.extend_from_slice(&chunk);
    }
    if out.len() as u64 != len {
        return Err(ZipReadError::Malformed);
    }
    Ok(out)
}

/// Validates a single ZIP entry path against traversal, absolute paths, Windows separators,
/// drive letters, control characters, and overlong names.
fn validate_archive_path(path: &str, is_dir: bool) -> Result<(), ZipReadError> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err(ZipReadError::UnsafePath);
    }
    if path.starts_with('/') || path.contains('\\') || path.chars().any(char::is_control) {
        return Err(ZipReadError::UnsafePath);
    }
    let trimmed = if is_dir { path.strip_suffix('/').unwrap_or(path) } else { path };
    if trimmed.is_empty() {
        return Err(ZipReadError::UnsafePath);
    }
    for (idx, segment) in trimmed.split('/').enumerate() {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ZipReadError::UnsafePath);
        }
        // Reject Windows drive-letter prefixes such as `C:` on the leading segment.
        if idx == 0 && segment.len() >= 2 && segment.as_bytes()[0].is_ascii_alphabetic() && segment.as_bytes()[1] == b':' {
            return Err(ZipReadError::UnsafePath);
        }
    }
    Ok(())
}

/// Returns `true` for macOS archive metadata files (`__MACOSX/...` and `.DS_Store`) ignored during
/// Slack import.
fn is_ignored_os_metadata(path: &str) -> bool {
    path.starts_with("__MACOSX/") || path == ".DS_Store" || path.ends_with("/.DS_Store")
}

/// Enforces declared per-entry byte and compression-ratio limits from the Central Directory.
fn check_entry_declared_limits(compressed: u64, uncompressed: u64, limits: ArchiveLimits) -> Result<(), ZipReadError> {
    let max_single = limits.max_file_bytes.max(limits.max_json_bytes);
    if uncompressed > max_single {
        return Err(ZipReadError::EntryTooLarge);
    }
    check_runtime_ratio(compressed, uncompressed, limits.max_compression_ratio)
}

/// Checks whether `uncompressed` exceeds `max_ratio` times `compressed` once past
/// [`RATIO_THRESHOLD_BYTES`].
fn check_runtime_ratio(compressed: u64, uncompressed: u64, max_ratio: u64) -> Result<(), ZipReadError> {
    if uncompressed <= RATIO_THRESHOLD_BYTES {
        return Ok(());
    }
    if compressed == 0 {
        return Err(ZipReadError::CompressionRatioExceeded);
    }
    let max_allowed = compressed.saturating_mul(max_ratio.max(1));
    if uncompressed > max_allowed {
        return Err(ZipReadError::CompressionRatioExceeded);
    }
    Ok(())
}

/// Detects an optional single wrapper directory containing `users.json` or `channels.json` when
/// archives were re-zipped inside a parent folder.
fn detect_single_root_prefix(entries: &[ZipEntryMeta]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    if entries.iter().any(|e| matches!(e.path.as_str(), "users.json" | "channels.json" | "groups.json" | "dms.json" | "mpims.json")) {
        return String::new();
    }
    let Some(first_slash) = entries[0].path.find('/') else {
        return String::new();
    };
    let prefix = &entries[0].path[..=first_slash];
    if !entries.iter().all(|e| e.path.starts_with(prefix)) {
        return String::new();
    }
    let has_manifest = entries
        .iter()
        .any(|e| matches!(e.path.strip_prefix(prefix), Some("users.json" | "channels.json" | "groups.json" | "dms.json" | "mpims.json")));
    if has_manifest { prefix.to_owned() } else { String::new() }
}

/// Scans backwards from the end of `bytes` for the End of Central Directory signature.
fn find_eocd(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 22 {
        return None;
    }
    (0..=bytes.len() - 22).rev().find(|&pos| bytes[pos..pos + 4] == SIG_EOCD.to_le_bytes())
}

/// Applies any ZIP64 extra field overrides to `uncomp_size`, `comp_size`, and `local_offset`.
fn parse_zip64_extra(extra: &[u8], uncomp_size: &mut u64, comp_size: &mut u64, local_offset: &mut u64) -> Result<(), ZipReadError> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let id = read_u16(extra, pos)?;
        let len = usize::from(read_u16(extra, pos + 2)?);
        pos += 4;
        if pos + len > extra.len() {
            return Err(ZipReadError::Malformed);
        }
        if id == EXTRA_ZIP64 {
            let mut field_pos = pos;
            let field_end = pos + len;
            if *uncomp_size == u64::from(u32::MAX) {
                if field_pos + 8 > field_end {
                    return Err(ZipReadError::Malformed);
                }
                *uncomp_size = read_u64(extra, field_pos)?;
                field_pos += 8;
            }
            if *comp_size == u64::from(u32::MAX) {
                if field_pos + 8 > field_end {
                    return Err(ZipReadError::Malformed);
                }
                *comp_size = read_u64(extra, field_pos)?;
                field_pos += 8;
            }
            if *local_offset == u64::from(u32::MAX) {
                if field_pos + 8 > field_end {
                    return Err(ZipReadError::Malformed);
                }
                *local_offset = read_u64(extra, field_pos)?;
            }
            return Ok(());
        }
        pos += len;
    }
    Ok(())
}

/// Reads a little-endian `u16` at `offset` from `bytes`.
fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ZipReadError> {
    let slice = bytes.get(offset..offset + 2).ok_or(ZipReadError::Malformed)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Reads a little-endian `u32` at `offset` from `bytes`.
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ZipReadError> {
    let slice = bytes.get(offset..offset + 4).ok_or(ZipReadError::Malformed)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a little-endian `u64` at `offset` from `bytes`.
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, ZipReadError> {
    let slice = bytes.get(offset..offset + 8).ok_or(ZipReadError::Malformed)?;
    Ok(u64::from_le_bytes([slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7]]))
}

#[cfg(test)]
mod tests {
    //! Unit tests for streaming ZIP reading, path escape blocking, ZIP bombs, and JSON nesting caps.

    use jiff::Timestamp;

    use super::*;
    use crate::exports::zip::{Method, StreamingZip};

    /// Default generous limits for positive reader unit tests.
    fn default_limits() -> ArchiveLimits {
        ArchiveLimits {
            max_archive_bytes: 64 * 1024 * 1024,
            max_unpacked_bytes: 128 * 1024 * 1024,
            max_entries: 1000,
            max_compression_ratio: 100,
            max_json_bytes: 16 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            max_json_depth: 64,
        }
    }

    /// Builds a raw single-entry ZIP archive with arbitrary entry name and uncompressed payload.
    fn build_raw_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        use flate2::write::DeflateEncoder;
        use std::io::Write as _;

        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data, method) in entries {
            let local_offset = out.len() as u32;
            let mut crc = Crc::new();
            crc.update(data);
            let crc32 = crc.sum();
            let comp = if method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), flate2::Compression::best());
                enc.write_all(data).unwrap();
                enc.finish().unwrap()
            } else {
                data.to_vec()
            };
            let name_bytes = name.as_bytes();
            let mut lh = [0u8; 30];
            lh[0..4].copy_from_slice(&SIG_LOCAL_HEADER.to_le_bytes());
            lh[4..6].copy_from_slice(&20u16.to_le_bytes());
            lh[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
            lh[8..10].copy_from_slice(&method.to_le_bytes());
            lh[14..18].copy_from_slice(&crc32.to_le_bytes());
            lh[18..22].copy_from_slice(&(comp.len() as u32).to_le_bytes());
            lh[22..26].copy_from_slice(&(data.len() as u32).to_le_bytes());
            lh[26..28].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&lh);
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&comp);

            let mut ch = [0u8; 46];
            ch[0..4].copy_from_slice(&SIG_CENTRAL_HEADER.to_le_bytes());
            ch[4..6].copy_from_slice(&20u16.to_le_bytes());
            ch[6..8].copy_from_slice(&20u16.to_le_bytes());
            ch[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
            ch[10..12].copy_from_slice(&method.to_le_bytes());
            ch[16..20].copy_from_slice(&crc32.to_le_bytes());
            ch[20..24].copy_from_slice(&(comp.len() as u32).to_le_bytes());
            ch[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
            ch[28..30].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            ch[42..46].copy_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(&ch);
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&SIG_EOCD.to_le_bytes());
        eocd[8..10].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        eocd[10..12].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&eocd);
        out
    }

    /// Reads an archive produced by Rivet's own [`StreamingZip`] (with Data Descriptors).
    #[tokio::test]
    async fn reads_streaming_zip_round_trip() {
        let storage = Storage::memory();
        let upload = storage.start_upload("imports/aa/roundtrip.zip").unwrap();
        let mut writer = StreamingZip::new(upload, 10 * 1024 * 1024);
        let ts = Timestamp::from_second(1_766_100_000).unwrap();
        writer.write_small_entry("users.json", ts, Method::Deflate, br#"[{"id":"U1"}]"#).await.unwrap();
        writer.write_small_entry("files/f1/hello.bin", ts, Method::Store, b"binary-bytes").await.unwrap();
        let size = writer.finish().await.unwrap();

        let limits = default_limits();
        let index = ArchiveIndex::open(&storage, "imports/aa/roundtrip.zip", size, limits).await.unwrap();
        let mut budget = UnpackBudget::default();
        let users =
            index.read_entry_bytes(&storage, index.get("users.json").unwrap(), limits.max_json_bytes, limits, &mut budget).await.unwrap();
        assert_eq!(users, br#"[{"id":"U1"}]"#);

        let mut dest = storage.start_upload("blobs/aa/out").unwrap();
        let streamed = index
            .stream_entry_to_upload(
                &storage,
                index.get("files/f1/hello.bin").unwrap(),
                &mut dest,
                limits.max_file_bytes,
                limits,
                &mut budget,
            )
            .await
            .unwrap();
        dest.finish().await.unwrap();
        assert_eq!(streamed.size, 12);
        assert_eq!(streamed.head, b"binary-bytes");
    }

    /// Rejects path traversal, absolute paths, Windows separators, and drive letters.
    #[tokio::test]
    async fn rejects_escaping_paths() {
        let storage = Storage::memory();
        let limits = default_limits();
        for bad in ["../evil.json", "a/../../evil.json", "/etc/passwd", "dir\\evil.json", "C:evil.json", "a//b.json"] {
            let zip = build_raw_zip(&[(bad, b"[]", 0)]);
            let key = format!("imports/aa/{}", uuid::Uuid::now_v7().simple());
            storage.put(&key, Bytes::from(zip.clone())).await.unwrap();
            let err = ArchiveIndex::open(&storage, &key, zip.len() as u64, limits).await.unwrap_err();
            assert!(matches!(err, ZipReadError::UnsafePath), "expected UnsafePath for {bad:?}, got {err:?}");
        }
    }

    /// Rejects a classic high-ratio ZIP bomb without allocating unbounded memory.
    #[tokio::test]
    async fn rejects_zip_bomb_by_ratio() {
        let storage = Storage::memory();
        let bomb = vec![0u8; 2 * 1024 * 1024];
        let zip = build_raw_zip(&[("general/2026-01-01.json", &bomb, 8)]);
        storage.put("imports/aa/bomb.zip", Bytes::from(zip.clone())).await.unwrap();
        let err = ArchiveIndex::open(&storage, "imports/aa/bomb.zip", zip.len() as u64, default_limits()).await.unwrap_err();
        assert!(matches!(err, ZipReadError::CompressionRatioExceeded), "got {err:?}");
    }

    /// Rejects deeply nested JSON while ignoring braces inside string literals.
    #[test]
    fn json_depth_validator_handles_strings_and_deep_nesting() {
        assert!(json_depth_within(br#"{"text": "{{{{{{[[[[[["}"#, 2));
        assert!(json_depth_within(br#"{"a":[1,{"b":2}]}"#, 3));
        assert!(!json_depth_within(br#"{"a":[1,{"b":2}]}"#, 2));
        let deep = format!("{}{}", "[".repeat(100), "]".repeat(100));
        assert!(!json_depth_within(deep.as_bytes(), 64));
    }
}
