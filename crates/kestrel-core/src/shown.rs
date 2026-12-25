//! Files that are not text, as text that a model can read.

use serde::Serialize;

/// A picture in a file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Picture {
    /// The line of [`ShownFile::text`] that stands for it, counted from 1.
    pub line: usize,
    /// The content of the picture as base64.
    pub data: String,
}

/// What a model gets to read of a file.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShownFile {
    pub text: String,
    pub pictures: Vec<Picture>,
}
