use std::fmt;
use std::io;

/// Errors returned by Omoikane operations.
#[derive(Debug)]
pub enum Error {
    /// Underlying I/O failure (open/read/write/sync of the data file).
    Io(io::Error),
    /// `create_table` was called with a name that already exists.
    TableExists(String),
    /// The named table does not exist.
    TableNotFound(String),
    /// Invalid table definition (empty name, no columns, duplicate
    /// column names, zero-dimension vector, ...).
    InvalidSchema(String),
    /// A row was given a different number of values than the table has
    /// columns.
    ColumnCountMismatch { expected: usize, got: usize },
    /// A value's type does not match its column's declared type.
    TypeMismatch {
        column: String,
        expected: String,
        got: String,
    },
    /// A `Vector` value's length differs from the column's `Vector(n)`.
    VectorDimMismatch {
        column: String,
        expected: u32,
        got: usize,
    },
    /// The data file is not a valid Omoikane file (bad magic, unsupported
    /// version, undecodable record, ...).
    Corrupt(String),
    /// A SQL statement could not be parsed.
    Parse(String),
    /// A query is syntactically fine but semantically invalid (unknown
    /// column, bad field reference, invalid patch, ...).
    Query(String),
    /// An insert/update/delete would violate a declared foreign key.
    ForeignKeyViolation(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::TableExists(name) => write!(f, "table already exists: {name}"),
            Error::TableNotFound(name) => write!(f, "table not found: {name}"),
            Error::InvalidSchema(msg) => write!(f, "invalid schema: {msg}"),
            Error::ColumnCountMismatch { expected, got } => {
                write!(f, "column count mismatch: expected {expected}, got {got}")
            }
            Error::TypeMismatch {
                column,
                expected,
                got,
            } => write!(
                f,
                "type mismatch on column {column}: expected {expected}, got {got}"
            ),
            Error::VectorDimMismatch {
                column,
                expected,
                got,
            } => write!(
                f,
                "vector dimension mismatch on column {column}: expected {expected}, got {got}"
            ),
            Error::Corrupt(msg) => write!(f, "corrupt data file: {msg}"),
            Error::Parse(msg) => write!(f, "parse error: {msg}"),
            Error::Query(msg) => write!(f, "query error: {msg}"),
            Error::ForeignKeyViolation(msg) => {
                write!(f, "foreign key violation: {msg}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
