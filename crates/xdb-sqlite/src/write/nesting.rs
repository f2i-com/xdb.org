//! Running statements inside statements: trigger bodies and foreign-key actions.
//!
//! Each level goes through a whole `INSERT`/`UPDATE`/`DELETE`, which takes 7-9 KiB of stack in a
//! release build and up to 60 KiB in a debug build. SQLite allows 1000 levels, more than the
//! default stack of most threads can hold, and running out of stack aborts the host process.
//! So deep nesting continues on a fresh stack: a scoped thread that the caller waits for.
//! WebAssembly has no threads and gets a lower limit instead, which fits the stack that
//! `xdb-wasm` reserves and the one JavaScript engines have for its calls. Running out of that one
//! leaves the instance unusable. Workers of Chrome have the smallest one, 500 KB. A level takes up
//! to 1.2 KB of it, or 2 KB with [`COSTLY_LEVELS`], depending on what V8 has inlined by then.
//! `xdb-wasm/check-nesting.cjs` tests that this is enough.

use super::connection::SqliteConnection;
use crate::errors::{SqliteError, SqliteResult};

const IS_WASM: bool = cfg!(target_family = "wasm");

/// Deepest nesting of triggers and foreign-key actions (`SQLITE_LIMIT_TRIGGER_DEPTH`).
const MAX_NESTING: usize = if IS_WASM { 300 } else { 1000 };

/// How many levels one counts for, if it is nested in an upsert, in replacing rows, or in
/// `ON UPDATE` of a foreign key.
pub(super) const COSTLY_LEVELS: usize = if IS_WASM { 2 } else { 1 };

/// Levels run on the caller's own stack, whose size is unknown (1 MiB on a Windows main thread).
const LEVELS_ON_CALLER: usize = if cfg!(debug_assertions) { 6 } else { 32 };
const LEVELS_PER_THREAD: usize = 64;
const THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

const TOO_DEEP: &str = "triggers nested too deep";

impl SqliteConnection {
    /// Run `body` one nesting level down, which counts for `levels`.
    pub(super) fn nested<T: Send>(
        &mut self,
        levels: usize,
        body: impl FnOnce(&mut Self) -> SqliteResult<T> + Send,
    ) -> SqliteResult<T> {
        let depth = self.nesting;
        if depth >= MAX_NESTING {
            return Err(SqliteError::Sql(TOO_DEEP.to_string()));
        }
        self.nesting = depth + levels;
        let needs_stack = !IS_WASM
            && depth >= LEVELS_ON_CALLER
            && (depth - LEVELS_ON_CALLER).is_multiple_of(LEVELS_PER_THREAD);
        let result = if needs_stack {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .stack_size(THREAD_STACK_BYTES)
                    .spawn_scoped(scope, || body(self))
                    .map_err(|_| SqliteError::Sql(TOO_DEEP.to_string()))
                    .and_then(|worker| {
                        worker
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
            })
        } else {
            body(self)
        };
        self.nesting = depth;
        result
    }
}
