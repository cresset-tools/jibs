//! The `.jibsdump` on-disk format: a versioned, self-describing, compressed
//! snapshot of an import stream. Produced by `jibs import --dump-to <file>`
//! and consumed by `jibs load <file>`.
//!
//! Layout:
//!
//! ```text
//! [8 bytes magic "JIBSDUMP"][2 bytes format_version u16 LE]
//! <length-prefixed bincode DumpRecord> ...            (Table, Chunk, TableEnd)
//! <length-prefixed bincode DumpRecord::End>           (terminator)
//! ```
//!
//! Every data chunk is stored zstd-compressed: [`DumpWriter::write_chunk`]
//! compresses any chunk that isn't already compressed, so a dump on disk is
//! always compressed regardless of the wire compression that produced it.
//! Stored chunks use the same `[u32 LE original_len][zstd frame]` envelope as
//! the streaming protocol, so [`crate::loader`] can decompress them unchanged.

use std::io::{Read, Write};

use anyhow::{bail, Context, Result};
use bincode::{Decode, Encode};

use jibs_protocol::framing::{bincode_config, write_message_noflush};
use jibs_protocol::{
    AnonymizeRule, AnonymizeTarget, ColumnDef, ColumnFlags, CompressionMode, ForeignKeyDef, IndexDef,
    PreserveMatch, PreserveRule, SetRule, TableOptions, TriggerDef, ViewDef,
};

/// Magic bytes at the start of every `.jibsdump` file.
pub(crate) const MAGIC: &[u8; 8] = b"JIBSDUMP";

/// Current on-disk format version. Bump this on any incompatible change to the
/// preamble or [`DumpRecord`]; the loader refuses versions it doesn't know.
///
/// v2 added secondary indexes + table options to [`DumpRecord::Table`].
/// v3 added [`DumpRecord::ForeignKeys`], carrying the source schema's foreign
/// keys so a load into a fresh database can reconstruct them.
/// v4 added the preserve match clause: [`DumpRecord::Manifest`] moved to the
/// end of the enum with the new [`PreserveRule`]; the v3 manifest decodes as
/// [`DumpRecord::ManifestV3`], so v4 builds still read v3 dumps.
/// v5 added `auto_increment` to the table options, so a load restores the
/// source's AUTO_INCREMENT counters: [`DumpRecord::Table`] moved to the end of
/// the enum; the v4 table record decodes as [`DumpRecord::TableV4`]. v5 also
/// added [`DumpRecord::Triggers`].
/// v6 added each column's source definition (default, ON UPDATE, comment) and
/// place in the primary key, and the table comment: [`DumpRecord::Table`] moved to the end of the enum again;
/// the v5 table record decodes as [`DumpRecord::TableV5`].
/// v7 sends views as views: [`DumpRecord::Views`] carries their definitions
/// (last in the enum, so v6 records keep their indices), and a view is no
/// longer written as a table with a copy of its rows.
///
/// Compatibility policy: a jibs build loads dumps of its own version and the one
/// before it (N and N-1), so producers and consumers of published dumps can
/// upgrade in either order. The record layout is not self-describing (bincode),
/// so a bump must keep a frozen decoder for the previous layout. Checked-in
/// fixtures enforce this (`tests/fixtures/dump-v<N>.jibsdump`, generated from
/// `test/dump-fixture.jibs`): on a bump, add the new version's fixture and keep
/// the previous one loading. v3 is the first version under this policy; nothing
/// reads v1 or v2.
pub(crate) const FORMAT_VERSION: u16 = 7;

/// Oldest format version this build still reads (N-1, see above).
pub(crate) const MIN_FORMAT_VERSION: u16 = 6;

/// Length of the fixed preamble: 8-byte magic + 2-byte version.
const PREAMBLE_LEN: usize = 10;

/// zstd level used when the writer has to compress an otherwise-uncompressed
/// chunk. Matches the server's streaming compression level.
const ZSTD_LEVEL: i32 = 3;

/// Default per-record read cap (100 MiB), matching the client's default
/// `--max-message-size`. Overridable so dumps written with a raised wire cap
/// stay loadable.
pub(crate) const DEFAULT_MAX_RECORD_SIZE: usize = 100 * 1024 * 1024;

/// One record in a `.jibsdump` stream.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) enum DumpRecord {
    /// The v3 manifest (preserve rules without a match clause). Frozen: only
    /// read from v3 dumps, and [`DumpReader::next_record`] turns it into a
    /// [`DumpRecord::Manifest`], so callers never see it.
    ManifestV3 { preserves: Vec<PreserveRuleV3> },
    /// The v4 table record (options without `auto_increment`). Frozen: v4
    /// dumps are no longer read, but the variant keeps the indices of the
    /// records after it.
    TableV4 {
        name: String,
        columns: Vec<ColumnDefV5>,
        indexes: Vec<IndexDef>,
        options: TableOptionsV4,
        anon_rules: Option<Vec<DumpAnonymizeRule>>,
    },
    /// One chunk of TSV rows for a table. `data` is stored per `compression`
    /// (always `Zstd` as written by [`DumpWriter`]).
    Chunk {
        table: String,
        compression: CompressionMode,
        row_count: u16,
        data: Vec<u8>,
    },
    /// Marks a table fully written, with its final row count.
    TableEnd { table: String, row_count: u64 },
    /// Plan-level post-processing to replay after all data is loaded, so a
    /// `load` reproduces exactly what a live import would have produced. Written
    /// once, just before `End`, and only when there is something to run.
    PostProcess {
        /// `set { ... }` upsert blocks from the config.
        sets: Vec<SetRule>,
        /// Raw `after { ... }` SQL statements from the config.
        after_statements: Vec<String>,
    },
    /// Foreign key constraints from the source schema, applied after all data is
    /// loaded (with FK checks off). Written once, just before `End`. Always
    /// emitted (even empty) so it authoritatively describes the source's FK set,
    /// letting a load into a fresh database reconstruct them.
    ForeignKeys { foreign_keys: Vec<ForeignKeyDef> },
    /// Terminator. A complete dump ends with exactly one of these.
    End,
    /// Stream-level metadata, emitted once right after the preamble (before any
    /// `Table`). Carries plan-level rules the loader must honor up front —
    /// currently `preserve` rules, which must back up local rows *before* a
    /// table is dropped and recreated. Last in the enum (v4) so the variant
    /// indices of the v3 records stay the same.
    Manifest { preserves: Vec<PreserveRule> },
    /// The v5 table record (columns without their definition, options without
    /// the comment). Frozen: v5 dumps are no longer read, but the variant
    /// keeps the indices of the records after it.
    TableV5 {
        name: String,
        columns: Vec<ColumnDefV5>,
        indexes: Vec<IndexDef>,
        options: TableOptionsV5,
        anon_rules: Option<Vec<DumpAnonymizeRule>>,
    },
    /// Triggers from the source schema (none on ignored tables), recreated after
    /// all data is loaded. Written once (even empty), just before `End`.
    Triggers { triggers: Vec<TriggerDef> },
    /// A table's schema. Emitted once per table, before any of its chunks.
    /// Last in the enum (v6) so the variant indices of the v5 records stay the
    /// same.
    Table {
        name: String,
        columns: Vec<ColumnDef>,
        /// Secondary indexes (unique + non-unique); PRIMARY lives in `columns`.
        indexes: Vec<IndexDef>,
        /// Table-level options (engine, default charset/collation, row
        /// format, AUTO_INCREMENT counter, comment).
        options: TableOptions,
        /// Anonymization rules that shaped the DDL (e.g. columns forced
        /// nullable). The data is already anonymized server-side; these are
        /// carried only so `load` recreates the exact same table definition.
        anon_rules: Option<Vec<DumpAnonymizeRule>>,
    },
    /// Views from the source schema (none that are ignored), created once the
    /// tables are loaded. Written once (even empty), just before `End`. Last
    /// in the enum (v7) so the variant indices of the v6 records stay the
    /// same.
    Views { views: Vec<ViewDef> },
}

/// A column as v4 and v5 dumps encode it (frozen layout): no `definition`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct ColumnDefV5 {
    pub(crate) name: String,
    pub(crate) type_name: String,
    pub(crate) full_type: String,
    pub(crate) max_length: Option<u64>,
    pub(crate) nullable: bool,
    pub(crate) is_primary_key: bool,
    pub(crate) charset: Option<String>,
    pub(crate) collation: Option<String>,
    pub(crate) flags: ColumnFlags,
}

impl From<ColumnDefV5> for ColumnDef {
    fn from(col: ColumnDefV5) -> Self {
        Self {
            name: col.name,
            type_name: col.type_name,
            full_type: col.full_type,
            max_length: col.max_length,
            nullable: col.nullable,
            is_primary_key: col.is_primary_key,
            charset: col.charset,
            collation: col.collation,
            flags: col.flags,
            // v5 didn't carry definitions: the column is rebuilt from the
            // fields above, without default or comment, as it was under v5.
            definition: None,
            // Nor the key order: a composite key follows the column order.
            primary_key_position: None,
        }
    }
}

/// Table options as v5 dumps encode them (frozen layout): no `comment`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct TableOptionsV5 {
    pub(crate) engine: Option<String>,
    pub(crate) charset: Option<String>,
    pub(crate) collation: Option<String>,
    pub(crate) row_format: Option<String>,
    pub(crate) auto_increment: Option<u64>,
}

/// Table options as v4 dumps encode them (frozen layout): no `auto_increment`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct TableOptionsV4 {
    pub(crate) engine: Option<String>,
    pub(crate) charset: Option<String>,
    pub(crate) collation: Option<String>,
    pub(crate) row_format: Option<String>,
}

/// A preserve rule as v3 dumps encode it (frozen layout).
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct PreserveRuleV3 {
    pub(crate) table: String,
    pub(crate) where_clause: String,
}

/// An anonymization rule as stored in a jibs dump: only what shapes the DDL.
///
/// Deliberately its own type rather than [`AnonymizeRule`], so wire-protocol
/// additions to that rule don't change the on-disk layout. A rule's row
/// condition (`anonymize t where "..."`) is left out: the data is already
/// anonymized, and a conditional `-> null` forces the column nullable exactly
/// like an unconditional one.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct DumpAnonymizeRule {
    pub(crate) column: String,
    pub(crate) target: AnonymizeTarget,
}

impl From<&AnonymizeRule> for DumpAnonymizeRule {
    fn from(rule: &AnonymizeRule) -> Self {
        Self {
            column: rule.column.clone(),
            target: rule.target.clone(),
        }
    }
}

impl From<DumpAnonymizeRule> for AnonymizeRule {
    fn from(rule: DumpAnonymizeRule) -> Self {
        Self {
            column: rule.column,
            target: rule.target,
            condition: None,
        }
    }
}

/// Writes a `.jibsdump` stream to any [`Write`] sink.
pub(crate) struct DumpWriter<W: Write> {
    inner: W,
}

impl<W: Write> DumpWriter<W> {
    /// Create a writer and emit the preamble (magic + version).
    pub(crate) fn new(mut inner: W) -> Result<Self> {
        inner.write_all(MAGIC)?;
        inner.write_all(&FORMAT_VERSION.to_le_bytes())?;
        Ok(Self { inner })
    }

    /// Write the stream manifest. Call once, right after `new`, before any
    /// table. Skips writing when there is nothing to carry.
    pub(crate) fn write_manifest(&mut self, preserves: &[PreserveRule]) -> Result<()> {
        if preserves.is_empty() {
            return Ok(());
        }
        let rec = DumpRecord::Manifest {
            preserves: preserves.to_vec(),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write a table's schema record.
    pub(crate) fn write_table(
        &mut self,
        name: &str,
        columns: &[ColumnDef],
        indexes: &[IndexDef],
        options: &TableOptions,
        anon_rules: Option<&[AnonymizeRule]>,
    ) -> Result<()> {
        let rec = DumpRecord::Table {
            name: name.to_string(),
            columns: columns.to_vec(),
            indexes: indexes.to_vec(),
            options: options.clone(),
            anon_rules: anon_rules.map(|rules| rules.iter().map(DumpAnonymizeRule::from).collect()),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write a data chunk, ensuring it is stored zstd-compressed.
    ///
    /// `incoming` is how `data` is currently compressed (as negotiated on the
    /// wire). If it isn't already `Zstd`, the chunk is compressed here so the
    /// dump on disk is always compressed.
    pub(crate) fn write_chunk(
        &mut self,
        table: &str,
        incoming: CompressionMode,
        row_count: u16,
        data: Vec<u8>,
    ) -> Result<()> {
        let data = match incoming {
            CompressionMode::Zstd => data,
            CompressionMode::None | CompressionMode::Auto => compress_zstd(&data)?,
        };
        let rec = DumpRecord::Chunk {
            table: table.to_string(),
            compression: CompressionMode::Zstd,
            row_count,
            data,
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write a table-complete record.
    pub(crate) fn write_table_end(&mut self, table: &str, row_count: u64) -> Result<()> {
        let rec = DumpRecord::TableEnd {
            table: table.to_string(),
            row_count,
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write the plan-level post-processing record (upsert `set` blocks and
    /// `after` statements) to replay on load. Skips writing when both are empty.
    pub(crate) fn write_post_process(
        &mut self,
        sets: &[SetRule],
        after_statements: &[String],
    ) -> Result<()> {
        if sets.is_empty() && after_statements.is_empty() {
            return Ok(());
        }
        let rec = DumpRecord::PostProcess {
            sets: sets.to_vec(),
            after_statements: after_statements.to_vec(),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write the source schema's foreign key constraints, to be reconstructed on
    /// load after all data is in place. Written unconditionally (even when
    /// empty) so the record authoritatively describes the source's FK set.
    pub(crate) fn write_foreign_keys(&mut self, foreign_keys: &[ForeignKeyDef]) -> Result<()> {
        let rec = DumpRecord::ForeignKeys {
            foreign_keys: foreign_keys.to_vec(),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write the source schema's views, created on load once the tables are
    /// in place.
    pub(crate) fn write_views(&mut self, views: &[ViewDef]) -> Result<()> {
        let rec = DumpRecord::Views {
            views: views.to_vec(),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Write the source schema's triggers, recreated on load after all data is
    /// in place.
    pub(crate) fn write_triggers(&mut self, triggers: &[TriggerDef]) -> Result<()> {
        let rec = DumpRecord::Triggers {
            triggers: triggers.to_vec(),
        };
        write_message_noflush(&mut self.inner, &rec)?;
        Ok(())
    }

    /// Emit the terminator and flush the underlying writer.
    pub(crate) fn finish(mut self) -> Result<()> {
        write_message_noflush(&mut self.inner, &DumpRecord::End)?;
        self.inner.flush()?;
        Ok(())
    }
}

/// Reads a `.jibsdump` stream from any [`Read`] source.
pub(crate) struct DumpReader<R: Read> {
    inner: R,
    max_record_size: usize,
}

impl<R: Read> DumpReader<R> {
    /// Create a reader, validating the preamble (magic + version). Records
    /// larger than `max_record_size` bytes are rejected.
    pub(crate) fn with_max_record_size(mut inner: R, max_record_size: usize) -> Result<Self> {
        let mut preamble = [0u8; PREAMBLE_LEN];
        inner
            .read_exact(&mut preamble)
            .context("failed to read dump header (file too short or not a .jibsdump)")?;
        if &preamble[..8] != MAGIC {
            bail!("not a jibs dump file (bad magic bytes)");
        }
        let version = u16::from_le_bytes([preamble[8], preamble[9]]);
        if !(MIN_FORMAT_VERSION..=FORMAT_VERSION).contains(&version) {
            bail!(
                "unsupported .jibsdump format version {} (this build understands v{}-v{}); \
                 re-create the dump with a matching jibs version",
                version,
                MIN_FORMAT_VERSION,
                FORMAT_VERSION
            );
        }
        Ok(Self {
            inner,
            max_record_size,
        })
    }

    /// Read the next record. Returns `Ok(None)` only at a clean record
    /// boundary (EOF with no bytes pending); a stream that ends part-way
    /// through a record's length prefix or body is a truncation error, not a
    /// clean end.
    pub(crate) fn next_record(&mut self) -> Result<Option<DumpRecord>> {
        // Length prefix — a clean EOF here (0 bytes) means end of stream.
        let mut len_bytes = [0u8; 4];
        match read_full(&mut self.inner, &mut len_bytes)? {
            ReadOutcome::Eof => return Ok(None),
            ReadOutcome::Partial => bail!("truncated dump: incomplete record length prefix"),
            ReadOutcome::Full => {}
        }

        let len = u32::from_le_bytes(len_bytes) as usize;
        if len > self.max_record_size {
            bail!(
                "dump record too large: {} bytes (max {} bytes, ~{} MiB); \
                 re-run `jibs load` with a larger --max-message-size",
                len,
                self.max_record_size,
                self.max_record_size / (1024 * 1024)
            );
        }

        let mut buf = vec![0u8; len];
        match read_full(&mut self.inner, &mut buf)? {
            ReadOutcome::Full => {}
            _ => bail!("truncated dump: record body ended early (expected {} bytes)", len),
        }

        let (rec, _) = bincode::decode_from_slice(&buf, bincode_config())
            .map_err(|e| anyhow::anyhow!("failed to decode dump record: {}", e))?;
        Ok(Some(match rec {
            DumpRecord::ManifestV3 { preserves } => DumpRecord::Manifest {
                preserves: preserves
                    .into_iter()
                    .map(|p| PreserveRule {
                        table: p.table,
                        where_clause: p.where_clause,
                        match_key: PreserveMatch::Replace,
                    })
                    .collect(),
            },
            DumpRecord::TableV4 { .. } => {
                bail!("v4 table record in a v{MIN_FORMAT_VERSION}+ dump")
            }
            DumpRecord::TableV5 { .. } => {
                bail!("v5 table record in a v{MIN_FORMAT_VERSION}+ dump")
            }
            rec => rec,
        }))
    }
}

/// Outcome of trying to fill a buffer from a reader.
enum ReadOutcome {
    /// The whole buffer was filled.
    Full,
    /// No bytes were read — a clean EOF at a record boundary.
    Eof,
    /// Some but not all bytes were read before EOF — truncation.
    Partial,
}

/// Fill `buf` completely, distinguishing a clean boundary EOF (zero bytes)
/// from a mid-buffer truncation.
fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<ReadOutcome> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            return Ok(if filled == 0 {
                ReadOutcome::Eof
            } else {
                ReadOutcome::Partial
            });
        }
        filled += n;
    }
    Ok(ReadOutcome::Full)
}

/// Compress `data` into the `[u32 LE original_len][zstd frame]` envelope that
/// [`crate::loader::maybe_decompress`] expects for `CompressionMode::Zstd`.
fn compress_zstd(data: &[u8]) -> Result<Vec<u8>> {
    // The envelope stores the original length as a u32; guard the cast so an
    // oversized chunk fails loudly instead of silently truncating the length.
    let original_len: u32 = data
        .len()
        .try_into()
        .map_err(|_| anyhow::anyhow!("chunk too large to compress: {} bytes (max {})", data.len(), u32::MAX))?;
    let compressed =
        zstd::encode_all(data, ZSTD_LEVEL).map_err(|e| anyhow::anyhow!("zstd compression failed: {}", e))?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(&original_len.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crate::loader::maybe_decompress;

    fn open(buf: Vec<u8>) -> Result<DumpReader<Cursor<Vec<u8>>>> {
        DumpReader::with_max_record_size(Cursor::new(buf), DEFAULT_MAX_RECORD_SIZE)
    }

    fn col(name: &str) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            type_name: "INT".to_string(),
            full_type: "int".to_string(),
            max_length: None,
            nullable: true,
            is_primary_key: false,
            charset: None,
            collation: None,
            flags: Default::default(),
            definition: None,
            primary_key_position: None,
        }
    }

    #[test]
    fn roundtrip_records() {
        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_table(
                "users",
                &[col("id"), col("name")],
                &[],
                &jibs_protocol::TableOptions::default(),
                None,
            )
            .unwrap();
            // Feed an uncompressed chunk; the writer must store it compressed.
            w.write_chunk("users", CompressionMode::None, 2, b"1\tAlice\n2\tBob\n".to_vec())
                .unwrap();
            w.write_table_end("users", 2).unwrap();
            w.finish().unwrap();
        }

        // File must start with the magic + version preamble.
        assert_eq!(&buf[..8], MAGIC);
        assert_eq!(u16::from_le_bytes([buf[8], buf[9]]), FORMAT_VERSION);

        let mut r = open(buf).unwrap();

        match r.next_record().unwrap().unwrap() {
            DumpRecord::Table { name, columns, .. } => {
                assert_eq!(name, "users");
                assert_eq!(columns.len(), 2);
            }
            other => panic!("expected Table, got {other:?}"),
        }

        match r.next_record().unwrap().unwrap() {
            DumpRecord::Chunk { table, compression, row_count, data } => {
                assert_eq!(table, "users");
                // Stored compressed regardless of the uncompressed input.
                assert!(matches!(compression, CompressionMode::Zstd));
                assert_eq!(row_count, 2);
                let tsv = maybe_decompress(data, compression).unwrap();
                assert_eq!(tsv, b"1\tAlice\n2\tBob\n");
            }
            other => panic!("expected Chunk, got {other:?}"),
        }

        assert!(matches!(
            r.next_record().unwrap().unwrap(),
            DumpRecord::TableEnd { row_count: 2, .. }
        ));
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::End));
        assert!(r.next_record().unwrap().is_none());
    }

    fn expect_err<T>(result: Result<T>) -> anyhow::Error {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        }
    }

    #[test]
    fn rejects_bad_magic() {
        let bytes = vec![0u8; PREAMBLE_LEN];
        let err = expect_err(open(bytes));
        assert!(err.to_string().contains("magic"));
    }

    #[test]
    fn rejects_unknown_version() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        let err = expect_err(open(bytes));
        assert!(err.to_string().contains("unsupported"));
    }

    #[test]
    fn rejects_versions_older_than_min() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(MIN_FORMAT_VERSION - 1).to_le_bytes());
        let err = expect_err(open(bytes));
        assert!(err.to_string().contains("unsupported"));
    }

    #[test]
    fn roundtrip_manifest_and_post_process() {
        let preserves = vec![PreserveRule {
            table: "users".to_string(),
            where_clause: "is_admin = 1".to_string(),
            match_key: PreserveMatch::Key(vec!["email".to_string()]),
        }];
        let sets = vec![SetRule {
            table: "config".to_string(),
            match_clause: vec![],
            assignments: vec![],
        }];
        let after = vec!["UPDATE users SET x = 1".to_string()];

        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_manifest(&preserves).unwrap();
            w.write_table(
                "users",
                &[col("id")],
                &[],
                &jibs_protocol::TableOptions::default(),
                None,
            )
            .unwrap();
            w.write_table_end("users", 0).unwrap();
            w.write_post_process(&sets, &after).unwrap();
            w.finish().unwrap();
        }

        let mut r = open(buf).unwrap();
        match r.next_record().unwrap().unwrap() {
            DumpRecord::Manifest { preserves } => {
                assert_eq!(preserves.len(), 1);
                assert_eq!(preserves[0].table, "users");
                assert_eq!(preserves[0].match_key, PreserveMatch::Key(vec!["email".to_string()]));
            }
            other => panic!("expected Manifest first, got {other:?}"),
        }
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::Table { .. }));
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::TableEnd { .. }));
        match r.next_record().unwrap().unwrap() {
            DumpRecord::PostProcess { sets, after_statements } => {
                assert_eq!(sets.len(), 1);
                assert_eq!(after_statements, vec!["UPDATE users SET x = 1".to_string()]);
            }
            other => panic!("expected PostProcess, got {other:?}"),
        }
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::End));
    }

    #[test]
    fn roundtrip_foreign_keys() {
        let fks = vec![ForeignKeyDef {
            table: "orders".to_string(),
            constraint: "fk_orders_user".to_string(),
            columns: vec!["user_id".to_string()],
            ref_table: "users".to_string(),
            ref_columns: vec!["id".to_string()],
            update_rule: "NO ACTION".to_string(),
            delete_rule: "CASCADE".to_string(),
        }];

        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_table(
                "users",
                &[col("id")],
                &[],
                &jibs_protocol::TableOptions::default(),
                None,
            )
            .unwrap();
            w.write_table_end("users", 0).unwrap();
            w.write_foreign_keys(&fks).unwrap();
            w.finish().unwrap();
        }

        let mut r = open(buf).unwrap();
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::Table { .. }));
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::TableEnd { .. }));
        match r.next_record().unwrap().unwrap() {
            DumpRecord::ForeignKeys { foreign_keys } => {
                assert_eq!(foreign_keys.len(), 1);
                assert_eq!(foreign_keys[0].constraint, "fk_orders_user");
                assert_eq!(foreign_keys[0].ref_table, "users");
                assert_eq!(foreign_keys[0].delete_rule, "CASCADE");
            }
            other => panic!("expected ForeignKeys, got {other:?}"),
        }
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::End));
    }

    #[test]
    fn roundtrip_triggers() {
        let triggers = vec![jibs_protocol::TriggerDef {
            name: "trg_products_after_insert".to_string(),
            table: "products".to_string(),
            timing: "AFTER".to_string(),
            event: "INSERT".to_string(),
            statement: "INSERT INTO products_cl (entity_id) VALUES (NEW.id)".to_string(),
            sql_mode: "ANSI_QUOTES".to_string(),
        }];

        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_foreign_keys(&[]).unwrap();
            w.write_triggers(&triggers).unwrap();
            w.finish().unwrap();
        }

        let mut r = open(buf).unwrap();
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::ForeignKeys { .. }));
        match r.next_record().unwrap().unwrap() {
            DumpRecord::Triggers { triggers } => {
                assert_eq!(triggers.len(), 1);
                assert_eq!(triggers[0].name, "trg_products_after_insert");
                assert_eq!(triggers[0].sql_mode, "ANSI_QUOTES");
            }
            other => panic!("expected Triggers, got {other:?}"),
        }
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::End));
    }

    #[test]
    fn roundtrip_views() {
        let views = vec![jibs_protocol::ViewDef {
            name: "order_totals".to_string(),
            statement: "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `order_totals` AS select 1 AS `one`"
                .to_string(),
            character_set_client: "utf8mb4".to_string(),
            collation_connection: "utf8mb4_0900_ai_ci".to_string(),
        }];

        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_views(&views).unwrap();
            w.finish().unwrap();
        }

        let mut r = open(buf).unwrap();
        match r.next_record().unwrap().unwrap() {
            DumpRecord::Views { views } => {
                assert_eq!(views.len(), 1);
                assert_eq!(views[0].name, "order_totals");
                assert_eq!(views[0].collation_connection, "utf8mb4_0900_ai_ci");
            }
            other => panic!("expected Views, got {other:?}"),
        }
        assert!(matches!(r.next_record().unwrap().unwrap(), DumpRecord::End));
    }

    /// A stream truncated mid-record must be an error, not a clean end.
    #[test]
    fn truncation_is_an_error_not_clean_eof() {
        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_table(
                "users",
                &[col("id"), col("name")],
                &[],
                &jibs_protocol::TableOptions::default(),
                None,
            )
            .unwrap();
            w.write_chunk("users", CompressionMode::None, 2, b"1\tAlice\n".to_vec())
                .unwrap();
            w.finish().unwrap();
        }

        // Cut inside a record body (past the End record and into the chunk),
        // so the stream ends mid-record rather than at a clean boundary.
        let truncated = buf[..buf.len() - 8].to_vec();

        let mut r = open(truncated).unwrap();
        // Read until we either hit an error (correct) or a clean EOF (wrong).
        let mut err = None;
        loop {
            match r.next_record() {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        let err = err.expect("truncated dump must surface an error, not a clean EOF");
        assert!(err.to_string().contains("truncated"), "got: {err}");
    }

    #[test]
    fn rejects_oversized_record() {
        let mut buf = Vec::new();
        {
            let mut w = DumpWriter::new(&mut buf).unwrap();
            w.write_table(
                "users",
                &[col("id")],
                &[],
                &jibs_protocol::TableOptions::default(),
                None,
            )
            .unwrap();
            w.finish().unwrap();
        }
        // A cap smaller than the Table record forces a rejection.
        let mut r = DumpReader::with_max_record_size(Cursor::new(buf), 4).unwrap();
        let err = expect_err(r.next_record());
        assert!(err.to_string().contains("too large"), "got: {err}");
    }

    /// Checked-in dumps, one per format version this build must load. See the
    /// [`FORMAT_VERSION`] compatibility policy.
    const FIXTURES: &[(u16, &[u8])] = &[
        (3, include_bytes!("../tests/fixtures/dump-v3.jibsdump")),
        (4, include_bytes!("../tests/fixtures/dump-v4.jibsdump")),
        (5, include_bytes!("../tests/fixtures/dump-v5.jibsdump")),
        (6, include_bytes!("../tests/fixtures/dump-v6.jibsdump")),
        (7, include_bytes!("../tests/fixtures/dump-v7.jibsdump")),
    ];

    #[test]
    fn fixture_exists_for_current_version() {
        assert!(
            FIXTURES.iter().any(|(v, _)| *v == FORMAT_VERSION),
            "no fixture for format v{FORMAT_VERSION}: export test/dump-fixture.jibs to \
             crates/client/tests/fixtures/dump-v{FORMAT_VERSION}.jibsdump and add it to FIXTURES"
        );
    }

    #[test]
    fn loads_current_and_previous_version_fixtures() {
        for (version, bytes) in FIXTURES {
            if *version + 1 < FORMAT_VERSION {
                continue; // older than N-1: no longer supported
            }
            assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), *version);

            let mut r = open(bytes.to_vec())
                .unwrap_or_else(|e| panic!("v{version} fixture rejected: {e:#}"));
            let (mut manifest, mut tables, mut chunks, mut table_ends) = (0, 0, 0, 0);
            let (mut post_process, mut foreign_keys, mut end) = (0, 0, 0);
            let (mut counters, mut triggers) = (0, 0);
            let (mut definitions, mut comments, mut views) = (0, 0, 0);
            while let Some(rec) = r
                .next_record()
                .unwrap_or_else(|e| panic!("v{version} fixture failed to decode: {e:#}"))
            {
                assert_eq!(end, 0, "v{version} fixture has records after End");
                match rec {
                    DumpRecord::Manifest { preserves } => {
                        assert_eq!(preserves.len(), 1);
                        let expected = if *version >= 4 {
                            PreserveMatch::Unique
                        } else {
                            PreserveMatch::Replace
                        };
                        assert_eq!(preserves[0].match_key, expected, "v{version}");
                        manifest += 1;
                    }
                    DumpRecord::ManifestV3 { .. } => {
                        panic!("v{version}: ManifestV3 must be normalized by next_record")
                    }
                    DumpRecord::TableV4 { .. } | DumpRecord::TableV5 { .. } => {
                        panic!("v{version}: old table records must be normalized by next_record")
                    }
                    DumpRecord::Table {
                        name,
                        anon_rules,
                        options,
                        columns,
                        ..
                    } => {
                        if name == "users" {
                            assert!(anon_rules.is_some_and(|r| !r.is_empty()));
                        }
                        if options.auto_increment.is_some() {
                            counters += 1;
                        }
                        if columns.iter().any(|c| c.definition.is_some()) {
                            definitions += 1;
                        }
                        if options.comment.is_some() {
                            comments += 1;
                        }
                        tables += 1;
                    }
                    DumpRecord::Chunk { .. } => chunks += 1,
                    DumpRecord::TableEnd { .. } => table_ends += 1,
                    DumpRecord::PostProcess { sets, after_statements } => {
                        assert_eq!((sets.len(), after_statements.len()), (1, 1));
                        post_process += 1;
                    }
                    DumpRecord::ForeignKeys { foreign_keys: fks } => {
                        assert!(!fks.is_empty());
                        foreign_keys += 1;
                    }
                    DumpRecord::Triggers { triggers: t } => {
                        assert!(!t.is_empty());
                        triggers += 1;
                    }
                    DumpRecord::Views { views: v } => {
                        let order_totals = v.iter().find(|v| v.name == "order_totals");
                        assert!(
                            order_totals.is_some_and(|v| v.statement.contains(" VIEW ")
                                && !v.statement.contains("DEFINER=")),
                            "v{version}: {v:?}"
                        );
                        views += 1;
                    }
                    DumpRecord::End => end += 1,
                }
            }
            // v4 had no Triggers record; v5 writes it unconditionally.
            assert_eq!(triggers, usize::from(*version >= 5), "v{version}");
            assert_eq!((manifest, post_process, foreign_keys, end), (1, 1, 1, 1), "v{version}");
            // v5's fixture also has the counter-gap seed's tables.
            assert_eq!(tables, table_ends, "v{version}");
            assert!(tables >= 8, "v{version} fixture has {tables} tables");
            if *version >= 5 {
                assert!(counters > 0, "v{version} fixture carries no AUTO_INCREMENT counters");
            } else {
                assert_eq!(counters, 0, "v{version} decoded with counters it never had");
            }
            // v7 writes Views unconditionally, and no view as a table.
            assert_eq!(views, usize::from(*version >= 7), "v{version}");
            if *version >= 6 {
                // v6 wrote the seed's view as a table, without column definitions.
                let view_tables = usize::from(*version == 6);
                assert_eq!(
                    definitions,
                    tables - view_tables,
                    "v{version}: tables without column definitions"
                );
                assert!(comments > 0, "v{version} fixture carries no table comments");
            } else {
                assert_eq!((definitions, comments), (0, 0), "v{version} decoded with v6 fields");
            }
            assert!(chunks > 0, "v{version} fixture has no data chunks");
        }
    }
}
