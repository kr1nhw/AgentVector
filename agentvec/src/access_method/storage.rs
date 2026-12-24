//! On-disk storage layout identifiers.
//!
//! An index region records which storage layout its entries use, so a reader
//! knows how to decode them.  The layouts this crate writes are the plain
//! (uncompressed `f32`) layout and the RaBitQ-compressed layout used by the
//! immutable WARM/COLD segments; the remaining value is retained so indexes
//! written by earlier versions still report a name instead of failing to
//! describe themselves.

#[derive(PartialEq, Debug)]
pub enum StorageType {
    Plain = 0,
    // R.I.P. SbqSpeedup = 1,
    SbqCompression = 2,
    RabitqCompression = 3,
}

impl StorageType {
    pub fn from_u8(value: u8) -> Self {
        match value {
            0 => StorageType::Plain,
            2 => StorageType::SbqCompression,
            3 => StorageType::RabitqCompression,
            _ => panic!("Invalid storage type"),
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value.to_lowercase().as_str() {
            "plain" => StorageType::Plain,
            "bq_compression" | "memory_optimized" => StorageType::SbqCompression,
            "rabitq_compression" => StorageType::RabitqCompression,
            _ => panic!(
                "Invalid storage type. Must be 'plain', 'memory_optimized', or 'rabitq_compression'"
            ),
        }
    }
}
