//! Browser-to-shelf wireless transfer plumbing.
//!
//! The wifi task receives HTTP requests for books, custom font packs, and
//! firmware images, and coordinates with the display task (the single SD owner)
//! through a two-buffer 4 KB ping-pong. Listings (`/list`, `/fonts`,
//! `/firmware`) stream back over `LIST_CHUNKS` using the same loaned 4 KB
//! buffers so libraries of any size list completely and stay live after
//! uploads and deletes.

// riscv32imc has no CAS; portable-atomic provides it on single-core.
use portable_atomic::AtomicBool;

pub use proto::upload::{
    upload_firmware_short_alias, upload_font_short_alias, upload_short_alias,
    valid_book_short_name, valid_firmware_short_name, valid_font_short_name,
    wireless_epub_filename, wireless_firmware_filename, wireless_font_filename, UploadFilename,
    UploadShortName as UploadName,
};

/// True while a file body is streaming; the session-ending reset waits
/// for it so a done press cannot truncate a file mid-write.
pub static UPLOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// True from the moment Wi-Fi requests the upload session until board I/O has
/// closed it. Setting it before queuing the storage command closes the Exit
/// race where reset could otherwise beat the SD owner into the session.
pub static UPLOAD_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Outcome reported from the SD upload session back to the HTTP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadStatus {
    Ok,
    AlreadyExists,
    InvalidFormat,
    NotFound,
    StorageError,
}

/// Request sent from `wifi_task` to `sd_session::upload_session`.
pub enum UploadBegin {
    ListBooks,
    ListFonts,
    ListFirmware,
    WriteBook {
        name: UploadName,
        long_name: UploadFilename,
    },
    DeleteBook {
        name: UploadName,
        in_books: bool,
    },
    WriteFont {
        name: UploadName,
        long_name: UploadFilename,
        expected_len: usize,
    },
    DeleteFont {
        name: UploadName,
    },
    WriteFirmware {
        name: UploadName,
        long_name: UploadFilename,
        expected_len: usize,
    },
    DeleteFirmware {
        name: UploadName,
    },
    SaveWifi(app_core::WifiCredentials),
}

impl UploadBegin {
    pub fn expects_upload_chunks(&self) -> bool {
        matches!(
            self,
            Self::WriteBook { .. } | Self::WriteFont { .. } | Self::WriteFirmware { .. }
        )
    }

    pub fn is_list(&self) -> bool {
        matches!(self, Self::ListBooks | Self::ListFonts | Self::ListFirmware)
    }
}

pub struct UploadChunk {
    /// `None` only on aborts that have no buffer left to hand over.
    pub buffer: Option<&'static mut [u8]>,
    pub len: usize,
    pub last: bool,
    pub abort: bool,
}

/// One streamed chunk of a `/list`, `/fonts`, or `/firmware` response returned
/// from the SD session to `wifi_task`.
pub struct ListChunk {
    pub buffer: &'static mut [u8],
    pub len: usize,
    pub last: bool,
    pub ok: bool,
}
