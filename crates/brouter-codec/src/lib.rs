//! `.rd5` statistical tile compression codec matching `btools.codec.*`.

pub mod decoded_tile;
pub mod error;
pub mod micro_cache;
pub mod noisy_diff;
pub mod stat_coder;
pub mod tag_value;

pub use decoded_tile::{DecodedTile, TileLink, TileRestriction, TileVisitor};
pub use error::{CodecError, Result};
pub use micro_cache::{
    MicroCache, MicroCacheBuilder, MicroCacheVisitor, decode_micro_cache, expand_morton,
    shrink_morton,
};
pub use noisy_diff::{NoisyDiffDecoder, NoisyDiffEncoder};
pub use stat_coder::{StatBitReader, StatBitWriter};
pub use tag_value::{
    AccessType, TagValueDecoder, TagValueEncoder, TagValueValidator, TagValueWrapper, UsableTags,
};

/// Callback interface used during micro-cache decoding to snap waypoints to routable ways.
pub trait WaypointMatcher {
    fn start(
        &mut self,
        ilon_start: i32,
        ilat_start: i32,
        ilon_target: i32,
        ilat_target: i32,
        use_as_start_way: bool,
    ) -> bool;

    fn transfer_node(&mut self, ilon: i32, ilat: i32);

    fn end(&mut self);

    /// Monotonic version of persistent matcher state (waypoint radii, crosspoints and candidate
    /// lists). Repeat tile replays may only be skipped while this stays unchanged.
    fn state_version(&self) -> u64 {
        0
    }
}
