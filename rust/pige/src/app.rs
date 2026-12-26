//! Application state and the pure presentation helpers the shell builds on.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iced::window;
use iced::{Color, Size, Task};
use pige_core::account::AccountId;
use pige_core::api::{
    self, ConversationSummary as CoreConversationSummary, FolderSummary, ModelSnapshot,
};
use pige_core::mail::{FolderId, FolderKind as CoreFolderKind};
use pige_core::search::{SearchHit, SearchScope};
use pige_core::settings::Settings;

use crate::components::elastic_scroll::Motion;
use crate::components::{FolderKind, FolderView, ListRow};
use crate::message::Message;
use crate::screens::accounts::AccountsState;
use crate::screens::compose::ComposeState;
use crate::theme;

/// How long scrollbars stay visible after the last real scroll.
pub(crate) const SCROLLBAR_IDLE: Duration = Duration::from_millis(800);

/// The committed 256 px render of the app icon, embedded at compile time.
/// Android takes its icon from the manifest, so it never ships these bytes.
#[cfg(not(target_os = "android"))]
pub(crate) const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/app_icon_256.png");

/// The desktop window icon. A decode failure returns `None` rather than
/// blocking startup; Android ignores window icons and takes its launcher
/// icon from the manifest, so this stays `None` there.
#[cfg(not(target_os = "android"))]
pub(crate) fn window_icon() -> Option<iced::window::Icon> {
    let decoded = image::load_from_memory(APP_ICON_PNG).ok()?.to_rgba8();
    let (width, height) = decoded.dimensions();
    iced::window::icon::from_rgba(decoded.to_vec(), width, height).ok()
}

#[cfg(target_os = "android")]
pub(crate) fn window_icon() -> Option<iced::window::Icon> {
    None
}

/// One folder row in an account group, carrying the id navigation needs to
/// select it without re-resolving the snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct SectionFolder {
    pub id: FolderId,
    pub view: FolderView,
}

/// One account group in the navigation rail, with its folders already resolved
/// to plain view data.
#[derive(Debug, Clone, PartialEq)]
pub struct SectionView {
    pub account_id: AccountId,
    pub label: String,
    pub unread: u32,
    /// Inbox and recently opened folders, always listed.
    pub folders: Vec<SectionFolder>,
    /// The rest, listed under the account's folded "More" row.
    pub more: Vec<SectionFolder>,
}

/// The shell's single brief-message channel. A generation guard means a late
/// expiry from an older toast cannot dismiss a newer one.
#[derive(Debug, Default)]
pub(crate) struct Toast {
    pub(crate) current: Option<(u64, String)>,
    generation: u64,
}

impl Toast {
    /// Show `message`, replacing any current one, and return the generation
    /// whose expiry is allowed to clear it.
    pub(crate) fn show(&mut self, message: String) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.current = Some((self.generation, message));
        self.generation
    }

    /// Clear the toast only if it still belongs to `generation`.
    pub(crate) fn expire(&mut self, generation: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|(current, _)| *current == generation)
        {
            self.current = None;
        }
    }
}

/// A destructive recipient-learning action that waits for confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LearningConfirm {
    Clear(AccountId),
    Rebuild(AccountId),
}

/// The pane the open composer was launched from, so closing it returns to the
/// right place: the reader for a reply or forward, the list for new mail and
/// saved drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeOrigin {
    /// Opened over the reader (reply/forward from an open conversation).
    Reader,
    /// Opened over the list (new mail from the app bar, or a saved draft).
    List,
}

/// Everything the shell remembers between messages.
pub struct App {
    /// The latest authoritative cache view.
    pub snapshot: ModelSnapshot,
    /// Whether the compact/medium navigation drawer is showing.
    pub drawer_open: bool,
    /// The account whose folder is selected, if any.
    pub selected_account: Option<AccountId>,
    /// Accounts whose folder groups are collapsed.
    pub collapsed: HashSet<AccountId>,
    /// Accounts whose "More" folders are unfolded.
    pub more_open: HashSet<AccountId>,
    pub(crate) search: String,
    /// Whether the search field is showing. Hidden by default so the list gets
    /// the vertical space; the app-bar search button opens it.
    pub(crate) search_open: bool,
    /// The scope chip's current choice. Starts at All accounts and cycles
    /// through the selected account and folder when they exist.
    pub(crate) search_scope: SearchScope,
    /// The latest background search results.
    pub(crate) search_results: Vec<SearchHit>,
    /// Android's system font-scale factor. The window scales by this and the
    /// logical size is reduced to match, so breakpoints still see real points.
    pub(crate) scale: f32,
    /// Rendered-HTML reader state (see `crate::html_render`).
    pub(crate) html: crate::html_render::HtmlState,
    pub(crate) size: Size,
    /// Android safe-area insets; zero on desktop.
    pub(crate) insets: iced_android::Insets,
    pub(crate) dark: bool,
    pub(crate) list_motion: Motion,
    /// When a scrollable last reported a real vertical offset change. `None`
    /// means idle, so scrollbars stay hidden; see [`App::scrollbars_visible`].
    pub(crate) scroll_last: Option<std::time::Instant>,
    /// The last vertical offset seen, so layout-only notifications do not count
    /// as scrolling.
    pub(crate) scroll_offset: f32,
    /// The inbox app bar that scrolls away with the list.
    pub(crate) list_bar: crate::components::collapsing_bar::CollapsingBar,
    /// The same for the open conversation's header bar.
    pub(crate) reader_bar: crate::components::collapsing_bar::CollapsingBar,
    /// The single shared brief-message channel (a small dark card at the
    /// bottom). Errors and results both flow through it.
    pub(crate) toast: Toast,
    /// Whether the reader's earlier-message section is expanded.
    pub(crate) reader_expanded: bool,
    pub(crate) spin_phase: u32,
    /// Whether the reader's "Move to folder" picker is open.
    pub(crate) move_picker_open: bool,
    /// Whether the reader app-bar overflow menu is open.
    pub(crate) reader_menu_open: bool,
    /// Whether the reader's permanent-delete confirmation is open.
    pub(crate) delete_confirm_open: bool,
    /// Candidate backup names shown in the Advanced restore picker.
    pub(crate) restore_picker: Option<Vec<String>>,
    /// The backup name awaiting a restore confirmation.
    pub(crate) restore_confirm: Option<String>,
    /// Whether the Advanced factory-reset confirmation is open.
    pub(crate) confirm_reset: bool,
    /// A pending clear/rebuild of one account's learned recipients.
    pub(crate) learning_confirm: Option<LearningConfirm>,
    /// Whether the full-window account screen is showing.
    pub accounts_open: bool,
    /// The account list/form/confirmation state.
    pub accounts: AccountsState,
    /// Whether the full-window settings screen is showing.
    pub settings_open: bool,
    /// Whether the Advanced screen is showing (opened from Settings).
    pub advanced_open: bool,
    /// The settings being edited. Persisted to the store on `SettingsSave`.
    pub(crate) settings: Settings,
    /// The raw sync-interval text while it is being edited.
    pub(crate) settings_sync: String,
    /// The open compose surface, if any.
    pub compose: Option<ComposeState>,
    /// Where the open composer was launched from. `None` exactly when
    /// [`App::compose`] is `None`.
    pub(crate) compose_origin: Option<ComposeOrigin>,
    /// The docked composer's share of the reader-pane height. In-memory
    /// only; resets to [`DEFAULT_COMPOSE_SPLIT`] on relaunch. On panes
    /// shorter than the composer's minimum the drag clamp stores a share
    /// above 1 — [`crate::screens::compose::docked_screen`] re-clamps the
    /// rendered height.
    pub(crate) compose_split: f32,
    /// Whether the docked composer is collapsed to its slim bar.
    pub(crate) compose_collapsed: bool,
    /// The last cursor y of an active divider drag, in reader-column
    /// coordinates. `Some` once the drag has produced its first move (a
    /// grabbed-but-unmoved drag holds `None`); read only while
    /// [`Self::compose_dragging`].
    pub(crate) compose_drag_y: Option<f32>,
    /// Whether a divider drag is active (grabbed, not yet released).
    pub(crate) compose_dragging: bool,
}

/// The composer's share of the pane when it first docks.
pub(crate) const DEFAULT_COMPOSE_SPLIT: f32 = 0.45;
/// The docked composer never shrinks below this; the reader keeps its
/// minimum too, so both stay usable on short windows.
pub(crate) const COMPOSER_MIN_HEIGHT: f32 = 160.0;
pub(crate) const READER_MIN_HEIGHT: f32 = 120.0;

impl App {
    /// Build the shell around the process-wide cache. On Linux the core gets
    /// the Secret Service credential store, `xdg-open`, and real IMAP; other
    /// targets still use the in-memory adapters until their platform layer
    /// lands.
    pub fn new() -> (Self, Task<Message>) {
        let (_id, open) = window::open(window::Settings {
            size: Size::new(900.0, 700.0),
            icon: window_icon(),
            ..Default::default()
        });
        let (snapshot, init_error) = initialize_api();
        let selected_account = selection_account(&snapshot);
        let has_accounts = !snapshot.accounts.is_empty();

        // Start from the defaults and let the persisted settings arrive through
        // `SettingsLoaded`; `App::new` must not block the runtime on SQLite.
        let settings = Settings::default();
        let settings_sync = settings.sync_minutes.to_string();
        // A `System` theme keeps the dark default until the OS reports its
        // preference; a persisted `Light`/`Dark` mode is applied on load.
        let dark = true;

        // Light system-bar icons against the dark shell. No-op off Android.
        iced_android::set_system_bars_dark(true);

        let mut startup = vec![
            // The window's own scale factor sets the density rendered HTML
            // pages are rasterised at.
            open.then(window::scale_factor).map(Message::WindowScale),
            Task::perform(async { api::settings() }, Message::SettingsLoaded),
        ];
        // Sync-on-open: kick a background sync through the normal message path
        // (so SyncStarted/Finished and errors behave as usual) once an account
        // exists. Window creation is never blocked on the network.
        if has_accounts {
            startup.push(crate::update::synced_with_prefetch(api::sync_all()));
            // Bodies for headers already cached download alongside the sync
            // (taking turns with its pages), not only after it finishes.
            startup.push(crate::update::prefetch_task());
        }
        // An initialization problem (for example an unreadable configuration)
        // is surfaced through the same toast channel as any other message.
        if let Some(error) = init_error {
            startup.push(Task::done(Message::Error(error)));
        }
        let startup = Task::batch(startup);

        (
            App {
                snapshot,
                drawer_open: false,
                selected_account,
                collapsed: HashSet::new(),
                more_open: HashSet::new(),
                search: String::new(),
                search_open: false,
                search_scope: SearchScope::AllAccounts,
                search_results: Vec::new(),
                scale: 1.0,
                html: Default::default(),
                size: Size::new(900.0, 700.0),
                insets: iced_android::Insets::default(),
                dark,
                list_motion: Motion::new(),
                scroll_last: None,
                scroll_offset: 0.0,
                list_bar: Default::default(),
                reader_bar: Default::default(),
                toast: Toast::default(),
                reader_expanded: false,
                spin_phase: 0,
                move_picker_open: false,
                reader_menu_open: false,
                delete_confirm_open: false,
                restore_picker: None,
                restore_confirm: None,
                confirm_reset: false,
                learning_confirm: None,
                accounts_open: false,
                accounts: AccountsState::default(),
                settings_open: false,
                advanced_open: false,
                settings,
                settings_sync,
                compose: None,
                compose_origin: None,
                compose_split: DEFAULT_COMPOSE_SPLIT,
                compose_collapsed: false,
                compose_drag_y: None,
                compose_dragging: false,
            },
            startup,
        )
    }

    /// A shell with default state for unit tests: no window and no API
    /// initialization, so nothing is read from or written to the real
    /// configuration or data directory.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            snapshot: ModelSnapshot::default(),
            drawer_open: false,
            selected_account: None,
            collapsed: HashSet::new(),
            more_open: HashSet::new(),
            search: String::new(),
            search_open: false,
            search_scope: SearchScope::AllAccounts,
            search_results: Vec::new(),
            scale: 1.0,
            html: Default::default(),
            size: Size::new(900.0, 700.0),
            insets: iced_android::Insets::default(),
            dark: true,
            list_motion: Motion::new(),
            scroll_last: None,
            scroll_offset: 0.0,
            list_bar: Default::default(),
            reader_bar: Default::default(),
            toast: Toast::default(),
            reader_expanded: false,
            spin_phase: 0,
            move_picker_open: false,
            reader_menu_open: false,
            delete_confirm_open: false,
            restore_picker: None,
            restore_confirm: None,
            confirm_reset: false,
            learning_confirm: None,
            accounts_open: false,
            accounts: AccountsState::default(),
            settings_open: false,
            advanced_open: false,
            settings: Settings::default(),
            settings_sync: Settings::default().sync_minutes.to_string(),
            compose: None,
            compose_origin: None,
            compose_split: DEFAULT_COMPOSE_SPLIT,
            compose_collapsed: false,
            compose_drag_y: None,
            compose_dragging: false,
        }
    }

    /// Install a fresh snapshot and derive the navigation selection in one
    /// place for both event-driven and tick refreshes.
    pub(crate) fn apply_snapshot(&mut self, snapshot: ModelSnapshot) {
        if snapshot.revision < self.snapshot.revision {
            return;
        }
        self.selected_account = selection_account(&snapshot);
        if snapshot_matches_search(&snapshot, &self.search, &self.search_scope) {
            self.search_results = snapshot.search_results.clone();
        }
        self.snapshot = snapshot;
    }

    /// Whether any sync is running. Drives the app bar's progress spinner; a
    /// pull only displaces the list while the finger is down, so a sync never
    /// moves it.
    pub(crate) fn syncing(&self) -> bool {
        self.snapshot.status == pige_core::api::SyncStatus::Syncing
    }

    /// Whether scrollbars should be shown: only within [`SCROLLBAR_IDLE`] of the
    /// last real scroll. `components::scroller` reads this once per view.
    pub(crate) fn scrollbars_visible(&self) -> bool {
        self.scroll_last
            .is_some_and(|last| last.elapsed() < SCROLLBAR_IDLE)
    }

    /// Follow the Android system font scale. The renderer scales the whole
    /// window, so shrink the logical size by the same ratio; the layout then
    /// sees points comparable to before and keeps the same breakpoint.
    pub(crate) fn apply_system_scale(&mut self, scale: f32) {
        if !scale.is_finite() || scale <= 0.0 || (scale - self.scale).abs() < f32::EPSILON {
            return;
        }
        let ratio = self.scale / scale;
        self.size = Size::new(self.size.width * ratio, self.size.height * ratio);
        self.scale = scale;
    }
}

/// Whether a snapshot describes the current query and scope. Comparing the
/// trimmed query prevents old result sets from surviving whitespace edits or a
/// scope-chip change.
fn snapshot_matches_search(snapshot: &ModelSnapshot, query: &str, scope: &SearchScope) -> bool {
    let query = query.trim();
    !query.is_empty() && snapshot.search_query == query && &snapshot.search_scope == scope
}

/// Open the on-disk cache and return its first snapshot.
fn initialize_api() -> (ModelSnapshot, Option<String>) {
    if api::is_initialized() {
        return (api::snapshot(), None);
    }

    match api::init(crate::platform::config()) {
        // A quarantined or unreadable configuration is surfaced as a start-up
        // warning (it is emitted before the shell can subscribe to events, so
        // it is taken directly).
        Ok(()) => (api::snapshot(), api::take_startup_warning()),
        Err(error) => {
            log::error!("initialize pige api: {error}");
            (
                api::snapshot(),
                Some(format!("Could not open the local mail cache: {error}")),
            )
        }
    }
}

pub(crate) fn selection_account(snapshot: &ModelSnapshot) -> Option<AccountId> {
    if snapshot.unified_selected {
        return None;
    }
    snapshot
        .selected_folder
        .as_ref()
        .and_then(|folder| account_for_folder(snapshot, folder))
}

pub(crate) fn account_for_folder(snapshot: &ModelSnapshot, folder: &FolderId) -> Option<AccountId> {
    snapshot
        .sections
        .iter()
        .find(|section| section.folders.iter().any(|item| &item.id == folder))
        .map(|section| section.account_id.clone())
}

/// The first letter of the first and last words, uppercased.
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let Some(&first) = words.first() else {
        return "?".to_string();
    };
    let last = words.last().copied().unwrap_or(first);

    let mut initials = String::new();
    if let Some(letter) = first_letter(first) {
        initials.extend(letter.to_uppercase());
    }
    if words.len() > 1
        && let Some(letter) = first_letter(last)
    {
        initials.extend(letter.to_uppercase());
    }

    if initials.is_empty() {
        "?".to_string()
    } else {
        initials
    }
}

fn first_letter(word: &str) -> Option<char> {
    word.chars()
        .find(|character| character.is_alphanumeric())
        .or_else(|| word.chars().next())
}

/// A stable, muted avatar colour for a contact name or address. The hash keeps
/// the same person the same colour across launches; the palette's avatar tones
/// keep every choice gentle and never turn a semantic colour into a name tag.
pub fn avatar_color(email: &str) -> Color {
    let palette = theme::active();
    let index = (address_hash(email) % palette.avatar_tones.len() as u64) as usize;
    palette.avatar_tones[index]
}

/// FNV-1a: unlike `DefaultHasher`, this stays stable across Rust releases and
/// gives an address the same colour every launch.
fn address_hash(email: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for byte in email.trim().to_ascii_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A short list-row date in the user's local time zone: time today, weekday
/// this week, month/day this year, and an ISO date for older mail.
pub fn format_list_date(now: i64, date: i64) -> String {
    format_list_date_in(now, date, local_offset)
}

/// A full date and time in the user's local zone, for the reader header:
/// `Fri, 19 Dec 2026, 14:05`.
pub fn format_full_date(date: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(date, 0).single() {
        Some(time) if date > 0 => time.format("%a, %-d %b %Y, %H:%M").to_string(),
        _ => String::new(),
    }
}

/// The local UTC offset in seconds at `unix`, honouring daylight saving for
/// that instant. Falls back to UTC for an out-of-range timestamp.
fn local_offset(unix: i64) -> i64 {
    use chrono::{Offset, TimeZone};
    chrono::Local
        .timestamp_opt(unix, 0)
        .single()
        .map(|time| i64::from(time.offset().fix().local_minus_utc()))
        .unwrap_or(0)
}

/// [`format_list_date`] with an explicit offset source, so tests are
/// independent of the machine's time zone.
fn format_list_date_in(now: i64, date: i64, offset: impl Fn(i64) -> i64) -> String {
    if date <= 0 {
        return String::new();
    }
    let now = now + offset(now);
    let date = date + offset(date);

    let now_days = now.max(0).div_euclid(86_400);
    let date_days = date.div_euclid(86_400);
    let seconds = date.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(date_days);

    if date_days == now_days {
        return format!("{:02}:{:02}", seconds / 3_600, (seconds % 3_600) / 60);
    }

    let (now_year, _, _) = civil_from_days(now_days);
    let days_ago = now_days - date_days;
    if (1..=6).contains(&days_ago) {
        return WEEKDAYS[weekday_index(date_days)].to_string();
    }
    if year == now_year {
        return format!("{} {day}", MONTHS[(month - 1) as usize]);
    }

    format!("{year:04}-{month:02}-{day:02}")
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// 0 = Sunday, from days since 1970-01-01 (which was a Thursday).
fn weekday_index(days: i64) -> usize {
    (days + 4).rem_euclid(7) as usize
}

/// Convert days since the Unix epoch to a proleptic Gregorian date.
/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Resolve the navigation sections, hiding folders in collapsed accounts while
/// keeping each account's roll-up visible. Each account's folders split into
/// the always-listed ones (Inbox, recently opened, and the selected folder) and
/// the rest for its "More" row.
pub fn sections(snapshot: &ModelSnapshot, collapsed: &HashSet<AccountId>) -> Vec<SectionView> {
    snapshot
        .sections
        .iter()
        .map(|section| {
            let mut folders = Vec::new();
            let mut more = Vec::new();
            if !collapsed.contains(&section.account_id) {
                for folder in &section.folders {
                    let item = SectionFolder {
                        id: folder.id.clone(),
                        view: folder_view(folder),
                    };
                    if folder.recent || snapshot.selected_folder.as_ref() == Some(&folder.id) {
                        folders.push(item);
                    } else {
                        more.push(item);
                    }
                }
            }
            SectionView {
                account_id: section.account_id.clone(),
                label: section.label.clone(),
                unread: section.unread,
                folders,
                more,
            }
        })
        .collect()
}

fn folder_view(folder: &FolderSummary) -> FolderView {
    FolderView {
        name: folder.name.clone(),
        kind: match folder.kind {
            CoreFolderKind::Inbox => FolderKind::Inbox,
            CoreFolderKind::Sent => FolderKind::Sent,
            CoreFolderKind::Drafts => FolderKind::Drafts,
            CoreFolderKind::Trash => FolderKind::Trash,
            CoreFolderKind::Archive => FolderKind::Archive,
            CoreFolderKind::Junk => FolderKind::Spam,
            // Gmail's Starred and Important are ordinary folders to the core.
            CoreFolderKind::Other if folder.name.eq_ignore_ascii_case("Starred") => {
                FolderKind::Starred
            }
            CoreFolderKind::Other if folder.name.eq_ignore_ascii_case("Important") => {
                FolderKind::Important
            }
            CoreFolderKind::Other => FolderKind::Custom,
        },
        unread: folder.unread,
    }
}

/// Resolve an account's accent colour from the snapshot.
pub fn account_color(snapshot: &ModelSnapshot, account: &AccountId) -> Option<Color> {
    snapshot
        .accounts
        .iter()
        .find(|candidate| &candidate.id == account)
        .and_then(|candidate| theme::parse_hex_color(&candidate.color))
}

/// Turn one cached conversation into the plain row the list component draws.
pub fn row_view(conversation: &CoreConversationSummary, account_color: Option<Color>) -> ListRow {
    let sender = if conversation.sender.trim().is_empty() {
        "Unknown sender".to_string()
    } else {
        conversation.sender.clone()
    };
    let subject = if conversation.subject.trim().is_empty() {
        "(no subject)".to_string()
    } else {
        conversation.subject.clone()
    };

    ListRow {
        initials: initials(&sender),
        avatar_color: avatar_color(&sender),
        sender,
        date: format_list_date(now_unix(), conversation.date),
        subject,
        snippet: conversation.snippet.clone(),
        unread: conversation.unread,
        has_attachment: conversation.has_attachments,
        count: conversation.message_count,
        account_color,
    }
}

/// Turn one search hit into the same row shape as a conversation. Search hits
/// carry only match metadata, so snippet aggregation and unread count are
/// intentionally blank.
pub fn search_row_view(hit: &SearchHit, account_color: Option<Color>) -> ListRow {
    let sender = if hit.sender.trim().is_empty() {
        "Unknown sender".to_string()
    } else {
        hit.sender.clone()
    };
    let subject = if hit.subject.trim().is_empty() {
        "(no subject)".to_string()
    } else {
        hit.subject.clone()
    };

    ListRow {
        initials: initials(&sender),
        avatar_color: avatar_color(&sender),
        sender,
        date: format_list_date(now_unix(), hit.date),
        subject,
        snippet: String::new(),
        unread: false,
        has_attachment: false,
        count: 0,
        account_color,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use pige_core::api::{AccountSection, FolderSummary, ModelSnapshot, SyncStatus};
    use pige_core::mail::{FolderId, ThreadId};
    use pige_core::search::{SearchHit, SearchScope};

    #[test]
    fn syncing_tracks_the_sync_status() {
        let mut app = App::for_test();
        assert!(!app.syncing());
        app.snapshot.status = SyncStatus::Syncing;
        assert!(app.syncing());
        app.snapshot.status = SyncStatus::Idle;
        assert!(!app.syncing());
    }

    #[test]
    fn initials_use_first_and_last_words() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("ada@example.com"), "A");
        assert_eq!(initials("  grace   brewster  hopper  "), "GH");
        assert_eq!(initials(""), "?");
    }

    #[test]
    fn avatar_color_is_stable_for_an_address() {
        assert_eq!(
            avatar_color("ada@example.com"),
            avatar_color("ada@example.com")
        );
        assert_ne!(
            avatar_color("ada@example.com"),
            avatar_color("grace@example.com")
        );
    }

    #[test]
    fn list_dates_show_time_today_and_year_for_old_mail() {
        // 2026-03-08 12:00 UTC, a Sunday.
        let now = 1_772_971_200;
        // 2026-03-08 09:00 UTC.
        let today_9am = 1_772_960_400;
        // 2026-03-02 09:00 UTC, the Monday six days earlier.
        let six_days_ago = 1_772_442_000;
        // 2025-03-04 09:00 UTC.
        let last_year = 1_741_078_800;

        let utc = |_| 0;
        assert_eq!(format_list_date_in(now, today_9am, utc), "09:00");
        assert_eq!(format_list_date_in(now, six_days_ago, utc), "Mon");
        assert_eq!(format_list_date_in(now, last_year, utc), "2025-03-04");
    }

    #[test]
    fn list_dates_use_the_local_offset() {
        // 2026-03-08 12:00 UTC is 22:30 in Adelaide (UTC+10:30 in March).
        let now = 1_772_971_200;
        let adelaide = |_| 37_800;
        assert_eq!(format_list_date_in(now, now, adelaide), "22:30");
        // 2026-03-08 15:00 UTC is already the 9th in Adelaide: "today"
        // follows the local calendar, not UTC's.
        let later = now + 3 * 3_600;
        assert_eq!(format_list_date_in(later, later, adelaide), "01:30");
        assert_eq!(format_list_date_in(later, now, adelaide), "Sun");
    }

    fn folder(id: &str, name: &str, kind: CoreFolderKind, unread: u32) -> FolderSummary {
        FolderSummary {
            id: FolderId(id.into()),
            name: name.into(),
            kind,
            unread,
            recent: true,
        }
    }

    fn two_accounts() -> ModelSnapshot {
        ModelSnapshot {
            sections: vec![
                AccountSection {
                    account_id: AccountId("personal".into()),
                    label: "Personal".into(),
                    email: "ada@example.com".into(),
                    unread: 5,
                    capabilities: Default::default(),
                    folders: vec![
                        folder("p-inbox", "Inbox", CoreFolderKind::Inbox, 3),
                        folder("p-sent", "Sent", CoreFolderKind::Sent, 0),
                    ],
                },
                AccountSection {
                    account_id: AccountId("work".into()),
                    label: "Work".into(),
                    email: "grace@example.com".into(),
                    unread: 2,
                    capabilities: Default::default(),
                    folders: vec![folder("w-inbox", "Inbox", CoreFolderKind::Inbox, 2)],
                },
            ],
            ..ModelSnapshot::default()
        }
    }

    #[test]
    fn collapsed_accounts_hide_their_folders() {
        let snapshot = two_accounts();
        let collapsed = HashSet::from([AccountId("personal".into())]);

        let views = sections(&snapshot, &collapsed);

        assert_eq!(views[0].label, "Personal");
        assert_eq!(views[0].unread, 5);
        assert!(views[0].folders.is_empty());
        assert_eq!(views[1].folders.len(), 1);
    }

    #[test]
    fn two_accounts_render_in_user_order_with_labels_and_rollups() {
        let collapsed = HashSet::new();

        let views = sections(&two_accounts(), &collapsed);

        assert_eq!(views.len(), 2);
        assert_eq!(views[0].label, "Personal");
        assert_eq!(views[0].unread, 5);
        assert_eq!(views[0].folders.len(), 2);
        assert_eq!(views[0].folders[0].id, FolderId("p-inbox".into()));
        assert_eq!(views[0].folders[0].view.name, "Inbox");
        assert_eq!(views[0].folders[0].view.unread, 3);
        assert_eq!(views[1].label, "Work");
        assert_eq!(views[1].unread, 2);
        assert_eq!(views[1].folders.len(), 1);
    }

    #[test]
    fn folders_not_recently_opened_go_under_more_unless_selected() {
        let mut snapshot = two_accounts();
        snapshot.sections[0].folders[1].recent = false;
        snapshot.selected_folder = None;

        let views = sections(&snapshot, &HashSet::new());
        assert_eq!(views[0].folders.len(), 1);
        assert_eq!(views[0].more.len(), 1);

        // The open folder stays listed even when it is not recent.
        snapshot.selected_folder = Some(snapshot.sections[0].folders[1].id.clone());
        let views = sections(&snapshot, &HashSet::new());
        assert_eq!(views[0].folders.len(), 2);
        assert!(views[0].more.is_empty());
    }

    #[test]
    fn unified_selection_clears_the_account_selection() {
        let mut snapshot = two_accounts();
        snapshot.unified_selected = true;
        snapshot.selected_folder = None;

        assert!(snapshot.unified_selected);
        assert_eq!(selection_account(&snapshot), None);

        snapshot.unified_selected = false;
        snapshot.selected_folder = Some(FolderId("w-inbox".into()));
        assert_eq!(selection_account(&snapshot), Some(AccountId("work".into())));
    }

    #[test]
    fn conversation_summaries_become_list_rows() {
        let conversation = CoreConversationSummary {
            thread_id: ThreadId("thread".into()),
            account_id: AccountId("personal".into()),
            subject: "Notes on the analytical engine".into(),
            sender: "Ada Lovelace".into(),
            snippet: "The engine might compose elaborate music.".into(),
            date: 1_772_960_400,
            unread: true,
            message_count: 3,
            has_attachments: true,
        };

        let account = Color::from_rgb8(0x00, 0x89, 0x7b);
        let row = row_view(&conversation, Some(account));

        assert_eq!(row.initials, "AL");
        assert_eq!(row.sender, "Ada Lovelace");
        assert_eq!(row.subject, "Notes on the analytical engine");
        assert_eq!(row.snippet, "The engine might compose elaborate music.");
        assert!(row.unread);
        assert!(row.has_attachment);
        assert_eq!(row.count, 3);
        assert_eq!(row.account_color, Some(account));
        assert!(!row.date.is_empty());
    }

    #[test]
    fn system_scale_adjusts_the_layout_size_inversely() {
        let mut app = App::for_test();
        app.size = Size::new(900.0, 700.0);

        app.apply_system_scale(1.5);
        assert_eq!(app.scale, 1.5);
        assert!((app.size.width - 600.0).abs() < 0.01, "{:?}", app.size);
        assert!((app.size.height - 700.0 / 1.5).abs() < 0.01);

        app.apply_system_scale(1.0);
        assert_eq!(app.scale, 1.0);
        assert!((app.size.width - 900.0).abs() < 0.01);
    }

    #[test]
    fn showing_a_toast_replaces_the_previous_one() {
        let mut toast = Toast::default();
        let first = toast.show("one".to_string());
        assert_eq!(toast.current.as_ref().unwrap().1, "one");
        let second = toast.show("two".to_string());
        assert_ne!(first, second);
        assert_eq!(toast.current.as_ref().unwrap().1, "two");
    }

    #[test]
    fn expiry_only_clears_its_own_generation() {
        let mut toast = Toast::default();
        let first = toast.show("first".to_string());
        let second = toast.show("second".to_string());

        toast.expire(first);
        assert!(toast.current.is_some(), "a stale expiry must not dismiss");

        toast.expire(second);
        assert!(toast.current.is_none());
    }

    #[test]
    fn snapshots_only_apply_to_the_matching_trimmed_query_and_scope() {
        let folder = SearchScope::Folder(FolderId("inbox".into()));
        let snapshot = ModelSnapshot {
            search_query: "cats".into(),
            search_scope: folder.clone(),
            search_results: vec![SearchHit {
                thread_id: ThreadId("thread".into()),
                account_id: AccountId("personal".into()),
                subject: "Cats".into(),
                sender: "Ada".into(),
                date: 1,
            }],
            ..ModelSnapshot::default()
        };

        assert!(snapshot_matches_search(&snapshot, "  cats  ", &folder));
        assert!(!snapshot_matches_search(
            &snapshot,
            "cats",
            &SearchScope::AllAccounts
        ));
        assert!(!snapshot_matches_search(&snapshot, "dogs", &folder));
        assert!(!snapshot_matches_search(
            &snapshot,
            "   ",
            &SearchScope::AllAccounts
        ));
    }
}
