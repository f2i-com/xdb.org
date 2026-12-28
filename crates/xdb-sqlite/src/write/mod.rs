//! Stage S2 writable SQLite 3 engine: binary record encoder, ACID rollback-journal pager,
//! balanced SQLite 3 B-tree writer, and full read-write [`SqliteConnection`].

pub mod btree;
pub mod connection;
mod effects;
pub(crate) mod fast_scans;
pub(crate) mod fk;
mod index_batch;
mod keyed_rows;
mod leaf_edits;
mod leaf_space;
mod messages;
mod nesting;
pub mod pager;
pub mod record;
mod rename;
mod schema_functions;
pub mod seed;
mod table_batch;
pub(crate) mod trigger;

pub use btree::{
    check_integrity, check_integrity_metered, create_btree, drop_btree, index_delete, index_insert,
    table_delete, table_insert, table_max_rowid,
};
pub use connection::{ConnectionOptions, ExecResult, SqliteConnection};
pub use pager::WritePager;
pub use record::{encode_record, put_varint, varint_size};
pub use seed::{SeedInsertMode, SeedReport};
