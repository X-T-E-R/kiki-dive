//! Visual observation, one-shot capture ticket registry, revision tracking,
//! oversized image tiling, and isolated perception worker IPC client.

pub mod capture_registry;
pub mod observation_revision;
pub mod perception_client;
pub mod tiling;
pub mod visual_contract;

pub use visual_contract::{
    ParseVisualRegionsInput, ParseVisualRegionsOptions, ParseVisualRegionsOutput, VISUAL_REGIONS_SCHEMA,
    VisualActionCoordinateSpace, VisualCaptureProvenance, VisualCaptureSource, VisualContractValidationError,
    VisualParseError, VisualParseErrorCode, VisualParseTiming, VisualParseWarning, VisualParserMetadata, VisualRegion,
    VisualRegionBounds, VisualRegionKind, VisualScreenshotReference,
};
