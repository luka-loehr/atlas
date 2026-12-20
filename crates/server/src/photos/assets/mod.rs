//! Single assets: detail, media, upload, state changes.

mod caption;
mod info;
mod media;
mod state;
mod transcript;
mod upload;

pub use caption::{get_caption, put_caption};
pub use info::info;
pub use media::{original, thumb, tile, video};
pub use state::{
    TRASH_DAYS, archive, delete, empty_trash, favorite, lock, purge_expired, restore, rotate, trash,
};
pub use transcript::{get_transcript, put_transcript};
pub use upload::{exists, upload};
