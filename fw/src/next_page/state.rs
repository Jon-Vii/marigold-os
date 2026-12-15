//! Pure state machine for next-page staging (`fw::next_page`), separated from
//! hardware peripherals so host tests can verify staging and invalidation
//! transitions directly against `ReaderStore::page_fingerprint`.

use app_core::{ReadingPageKey, RenderRequest};

/// What `fb` and BW RAM hold while a page is staged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Staged {
    pub(crate) page: ReadingPageKey,
    pub(crate) store: u64,
}

/// The render the app last offered and the press count it was made at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) request: RenderRequest,
    pub(crate) presses: u32,
}

/// How a render used what was staged, for the `bench: render` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageUse {
    /// `fb` and BW RAM hold the frame: no render, no BW write.
    Hit,
    /// Nothing was staged.
    Nothing,
    /// Another page was staged.
    OtherPage,
    /// The page was staged, but the store has changed since.
    StoreChanged,
}

impl StageUse {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Nothing => "none",
            Self::OtherPage => "other_page",
            Self::StoreChanged => "store_changed",
        }
    }
}

pub(crate) struct StageState {
    pub(crate) offer: Option<Offer>,
    pub(crate) staged: Option<Staged>,
    /// An idle step invalidated a previously staged page for this offer
    /// (e.g. a provisional seed page settled, or this page's own spine moved):
    /// wait until idle preparation finishes (or a fresh offer arrives) before
    /// re-staging so we don't thrash on every idle step. Unrelated background
    /// spines leave `page_fingerprint` unchanged, so this stays false and
    /// staging remains active across the entire background build.
    invalidated_by_idle: bool,
}

impl StageState {
    pub(crate) const fn new() -> Self {
        Self {
            offer: None,
            staged: None,
            invalidated_by_idle: false,
        }
    }

    pub(crate) fn offer(&mut self, request: RenderRequest, presses: u32) {
        self.offer = request
            .reading_page_key()
            .is_some()
            .then_some(Offer { request, presses });
        self.invalidated_by_idle = false;
    }

    pub(crate) fn forget(&mut self) {
        self.offer = None;
        self.staged = None;
        self.invalidated_by_idle = false;
    }

    /// An idle preparation step ran and may have updated the store. Keep the
    /// staged page whenever its page-scoped fingerprint is unchanged (true for
    /// background spines outside the staged page's section/chapter). Drop it
    /// only if a button press moved on or the staged page's own fingerprint
    /// actually changed.
    pub(crate) fn idle_ran(
        &mut self,
        current_presses: u32,
        page_fingerprint: impl FnOnce(u32) -> u64,
    ) {
        let Some(staged) = self.staged else {
            return;
        };
        if self
            .offer
            .is_none_or(|offer| offer.presses != current_presses)
        {
            self.forget();
        } else if page_fingerprint(staged.page.page) != staged.store {
            self.staged = None;
            self.invalidated_by_idle = true;
        }
    }

    /// Whether there is staging to do once the task is quiet: an offer not
    /// yet staged, unless an idle step already invalidated this exact offer
    /// and idle preparation still has work left.
    pub(crate) fn due(&self, idle_pending: bool) -> bool {
        let Some(offer) = self.offer else {
            return false;
        };
        self.staged.map(|staged| staged.page) != offer.request.reading_page_key()
            && !(self.invalidated_by_idle && idle_pending)
    }

    /// A render arrived: whether `fb` and BW RAM already hold the frame it
    /// would draw. Either way the stage and the offer are spent.
    pub(crate) fn take(
        &mut self,
        request: RenderRequest,
        panel_ready: bool,
        page_fingerprint: impl FnOnce(u32) -> u64,
    ) -> StageUse {
        self.offer = None;
        self.invalidated_by_idle = false;
        let Some(staged) = self.staged.take().filter(|_| panel_ready) else {
            return StageUse::Nothing;
        };
        if request.reading_page_key() != Some(staged.page) {
            StageUse::OtherPage
        } else if page_fingerprint(staged.page.page) != staged.store {
            StageUse::StoreChanged
        } else {
            StageUse::Hit
        }
    }
}
