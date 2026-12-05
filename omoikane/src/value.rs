/// A single cell value.
///
/// `Timestamp` is stored as microseconds since the Unix epoch (UTC),
/// signed so pre-1970 instants are representable.
///
/// `Json` holds raw JSON text. The storage layer keeps it opaquely (no parsing);
/// the query/search layers interpret it.
///
/// `Null` is accepted for any column type, regardless of the declared
/// column type.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Timestamp(i64),
    Json(String),
    Vector(Vec<f32>),
}

impl Value {
    /// Short type name, used in error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "Null",
            Value::Int(_) => "Int",
            Value::Float(_) => "Float",
            Value::Text(_) => "Text",
            Value::Bool(_) => "Bool",
            Value::Timestamp(_) => "Timestamp",
            Value::Json(_) => "Json",
            Value::Vector(_) => "Vector",
        }
    }
}

/// The declared type of a table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColType {
    Int,
    Float,
    Text,
    Bool,
    Timestamp,
    Json,
    /// Fixed-dimension float vector (for embeddings; searched by the vector search API).
    Vector(u32),
}

impl ColType {
    /// Human-readable name, used in error messages.
    pub fn name(&self) -> String {
        match self {
            ColType::Int => "Int".to_string(),
            ColType::Float => "Float".to_string(),
            ColType::Text => "Text".to_string(),
            ColType::Bool => "Bool".to_string(),
            ColType::Timestamp => "Timestamp".to_string(),
            ColType::Json => "Json".to_string(),
            ColType::Vector(n) => format!("Vector({n})"),
        }
    }
}

/// One column of a table definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub ty: ColType,
}

impl Column {
    pub fn new(name: impl Into<String>, ty: ColType) -> Self {
        Column {
            name: name.into(),
            ty,
        }
    }
}

/// A stored row: auto-assigned `rowid` primary key, one value per table
/// column (in column order), plus free-form JSON extension attributes
/// (raw JSON text, conventionally an object; `"{}"` when unused).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub rowid: u64,
    pub values: Vec<Value>,
    pub attrs: String,
}
