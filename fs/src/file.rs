/// Copying files on disk.
pub mod copier;
/// Deleting files from disk.
pub mod deleter;
/// Reading files and directory entries from disk.
pub mod reader;
/// Renaming/moving files on disk.
pub mod renamer;
/// Replacing files on disk without writing them in place.
pub mod replacer;
/// Writing files to disk.
pub mod writer;

/// Filesystem-backed implementation of the file operation traits
#[derive(Debug)]
pub struct LocalFile;
