use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::commands::settings::{
    parse_keyboard_shortcuts, sanitize_keyboard_shortcuts, MenuItemPreference, MyPhotosRule,
    Settings,
};
use crate::services::immich_client::AssetSummary;

#[path = "metadata_search.rs"]
pub(crate) mod metadata_search;
#[path = "grid_cache.rs"]
mod grid_cache;

/// Boxed SQL parameters used when a query is assembled dynamically (e.g. the
/// optional [`AssetFilterCriteria`] fragment). Binding order matches the
/// positional `?N` placeholders in the assembled SQL.
type DynParams = Vec<Box<dyn rusqlite::ToSql>>;

pub(crate) fn normalize_folder_path(path: &str) -> Result<String, String> {
    let path = path.trim().replace('\\', "/");
    if path.chars().any(char::is_control) {
        return Err("Folder paths must not contain control characters".into());
    }
    if path.is_empty() || path.chars().all(|character| character == '/') {
        return Ok(String::new());
    }
    let drive = path.as_bytes().get(1) == Some(&b':')
        && path.as_bytes()[0].is_ascii_alphabetic()
        && (path.len() == 2 || path.as_bytes().get(2) == Some(&b'/'));
    if !path.starts_with('/') && !drive {
        return Err("Use an absolute folder path from the cached library".into());
    }
    let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| *part == "." || *part == "..") {
        return Err("Folder paths must not contain '.' or '..' segments".into());
    }
    let prefix = if path.starts_with("//") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    Ok(format!("{prefix}{}", parts.join("/")))
}

/// Root-folder (`/`) predicate: single-segment paths, or every `/`-rooted path
/// when `recursive`.
fn root_folder_clause(recursive: bool) -> &'static str {
    if recursive {
        "replace(original_path, char(92), '/') LIKE '/%'"
    } else {
        "replace(original_path, char(92), '/') LIKE '/%' AND replace(original_path, char(92), '/') NOT LIKE '/%/%'"
    }
}

/// Extra non-root folder predicate excluding subfolders, or nothing when
/// `recursive`. Expects `?2` to bind the 1-based start of the path remainder.
fn direct_child_clause(recursive: bool) -> &'static str {
    if recursive {
        ""
    } else {
        "\n                      AND instr(substr(replace(original_path, char(92), '/'), ?2), '/') = 0"
    }
}

/// Structured, combinable filter criteria applied on top of the base
/// search/filter for every photo-grid view (All Photos, albums, folders,
/// calendar months). All fields are optional and combine with AND. Filtering is
/// performed in SQL so the server-computed canvas layout stays consistent with
/// the windowed/paged results.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetFilterCriteria {
    /// Star rating 1-5 to compare against, combined with [`Self::rating_mode`].
    pub rating: Option<i64>,
    /// Comparison mode for [`Self::rating`]: "eq" (default), "gte" or "lte".
    pub rating_mode: Option<String>,
    /// When true, only favorite assets are included.
    pub favorite_only: Option<bool>,
    /// When true, only assets matching My Photos rules are included.
    pub my_photos_only: Option<bool>,
    /// Media type: "photo" (non-RAW images), "raw", "photo_raw" (all images) or
    /// "video".
    pub media_type: Option<String>,
    /// Exact camera (EXIF model) to match.
    pub camera: Option<String>,
    /// Person id to match via the `asset_people` junction table.
    pub person_id: Option<String>,
    /// Account id to scope the result set to a single account's assets.
    pub account_id: Option<String>,
    /// Album membership: "in_album" (in at least one cached album) or
    /// "not_in_album" (in no cached album).
    pub album_membership: Option<String>,
    /// Structured metadata search (see `metadata_search`), e.g.
    /// `camera:sony after:2023 -tag:work beach`.
    pub query: Option<String>,
}

impl AssetFilterCriteria {
    /// True when no field would constrain the result set, allowing callers to
    /// skip assembling the extra SQL fragment entirely.
    fn is_empty(&self) -> bool {
        self.rating.is_none()
            && self.favorite_only != Some(true)
            && self.my_photos_only != Some(true)
            && self
                .media_type
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            && self
                .camera
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            && self
                .person_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            && self
                .account_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            && !matches!(
                self.album_membership.as_deref().map(str::trim),
                Some("in_album" | "not_in_album")
            )
            && self
                .query
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }
}

/// Sort parameters controlling the order in which assets are returned.
/// The default (date_captured + desc) matches the pre-existing behaviour.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortParams {
    /// "date_captured" (default) or "filename".
    pub field: Option<String>,
    /// "asc" or "desc" (default).
    pub direction: Option<String>,
}

impl SortParams {
    /// Returns the SQL ORDER BY clause (without the `ORDER BY` keyword) for
    /// asset queries based on this sort configuration.
    pub fn order_by_clause(&self) -> String {
        let dir = self.sql_direction();
        match self.field.as_deref().unwrap_or("date_captured") {
            "filename" => format!("original_file_name COLLATE NOCASE {}", dir),
            _ => format!("file_created_at {} NULLS LAST, updated_at {}", dir, dir),
        }
    }

    /// Returns the SQL ORDER BY clause for a prefixed table alias (e.g. `a.`).
    pub fn order_by_clause_prefixed(&self, alias: &str) -> String {
        let dir = self.sql_direction();
        match self.field.as_deref().unwrap_or("date_captured") {
            "filename" => {
                format!("{alias}original_file_name COLLATE NOCASE {}", dir)
            }
            _ => format!(
                "{alias}file_created_at {} NULLS LAST, {alias}updated_at {}",
                dir, dir
            ),
        }
    }

    /// "ASC" or "DESC"
    pub fn sql_direction(&self) -> &str {
        match self.direction.as_deref().unwrap_or("desc") {
            "asc" => "ASC",
            _ => "DESC",
        }
    }

    /// For `get_asset_days` the day-key ordering follows the sort direction.
    pub fn day_key_order(&self) -> &str {
        match self.direction.as_deref().unwrap_or("desc") {
            "asc" => "ASC",
            _ => "DESC",
        }
    }

    /// True when the sort field is "filename" (vs date-based).
    pub fn is_filename_sort(&self) -> bool {
        self.field.as_deref() == Some("filename")
    }
}

/// Identifies the browsable view a filter dropdown should be scoped to, so the
/// Camera and People option lists only show values present in the assets the
/// user is currently looking at (All Photos, a single album, a folder or a
/// calendar month).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewScope {
    /// One of: "all", "album", "folder", "month".
    pub kind: String,
    /// Base filter ("all" | "favorites" | "archived"), used when `kind` == "all".
    pub filter: Option<String>,
    /// Album id, used when `kind` == "album".
    pub album_id: Option<String>,
    /// Folder path, used when `kind` == "folder".
    pub path: Option<String>,
    /// Include every subfolder of `path`, used when `kind` == "folder".
    pub recursive: Option<bool>,
    /// Year, used when `kind` == "month".
    pub year: Option<i32>,
    /// Month (1-12), used when `kind` == "month".
    pub month: Option<u32>,
}

/// Build a subquery selecting `asset_id` for every asset in the given view
/// scope, plus its bind params. Used to scope the Camera/People dropdown options
/// to the assets currently on screen.
fn scope_asset_ids_query(scope: &ViewScope) -> (String, DynParams) {
    let mut params: DynParams = Vec::new();
    let sql = match scope.kind.as_str() {
        "album" => {
            params.push(Box::new(scope.album_id.clone().unwrap_or_default()));
            "SELECT aa.asset_id AS asset_id FROM album_assets aa WHERE aa.album_id = ?".to_string()
        }
        "folder" => {
            let path = scope.path.clone().unwrap_or_else(|| "/".to_string());
            let recursive = scope.recursive.unwrap_or(false);
            if path == "/" && !recursive {
                "SELECT id AS asset_id FROM assets WHERE original_path LIKE '/%' AND original_path NOT LIKE '/%/%'".to_string()
            } else if path == "/" {
                format!(
                    "SELECT id AS asset_id FROM assets WHERE {}",
                    root_folder_clause(true)
                )
            } else if recursive {
                let path_prefix = format!("{}/", path);
                params.push(Box::new(path_prefix.chars().count() as i64));
                params.push(Box::new(path_prefix));
                "SELECT id AS asset_id FROM assets WHERE substr(replace(original_path, char(92), '/'), 1, ?) = ?".to_string()
            } else {
                let path_prefix = format!("{}/", path);
                let like_pattern = format!("{}%", path_prefix);
                let remaining_start = (path_prefix.len() + 1) as i64;
                params.push(Box::new(like_pattern));
                params.push(Box::new(remaining_start));
                "SELECT id AS asset_id FROM assets WHERE original_path LIKE ? AND instr(substr(original_path, ?), '/') = 0".to_string()
            }
        }
        "month" => {
            let month_key = format!(
                "{:04}-{:02}",
                scope.year.unwrap_or(0),
                scope.month.unwrap_or(0)
            );
            params.push(Box::new(month_key));
            "SELECT id AS asset_id FROM assets WHERE file_created_at IS NOT NULL AND substr(file_created_at, 1, 7) = ?".to_string()
        }
        _ => {
            let filter_clause = asset_filter_where_clause(scope.filter.as_deref());
            format!(
                "SELECT id AS asset_id FROM assets WHERE ({})",
                filter_clause
            )
        }
    };
    (sql, params)
}

/// Lowercased RAW file extensions used to distinguish RAW photos from regular
/// images. Hardcoded constants (no user input) so they are safe to inline.
const RAW_EXTENSIONS_SQL: &str = "'cr2','cr3','nef','nrw','arw','sr2','srf','raf','orf','rw2','raw','dng','pef','rwl','iiq','3fr','fff','dcr','kdc','mrw','mef','mos','x3f','erf','gpr','braw'";

/// Lowercased video file extensions, used together with `asset_type = 'VIDEO'`
/// to detect videos. Hardcoded constants (no user input).
const VIDEO_EXTENSIONS_SQL: &str = "'mp4','mov','webm','mkv','avi','m4v','3gp','3g2','mts','m2ts','ts','wmv','flv','mpg','mpeg','ogv'";

fn raw_predicate() -> String {
    format!(
        "LOWER(COALESCE(file_extension, '')) IN ({})",
        RAW_EXTENSIONS_SQL
    )
}

fn video_predicate() -> String {
    format!(
        "(UPPER(COALESCE(asset_type, '')) = 'VIDEO' OR LOWER(COALESCE(file_extension, '')) IN ({}))",
        VIDEO_EXTENSIONS_SQL
    )
}

fn normalize_date_only(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() != 10 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if bytes
        .iter()
        .enumerate()
        .any(|(idx, b)| idx != 4 && idx != 7 && !b.is_ascii_digit())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn normalized_asset_day(input: Option<&str>) -> Option<String> {
    let value = input?;
    if value.len() < 10 {
        return None;
    }
    normalize_date_only(&value[0..10])
}

fn load_my_photos_rules(conn: &Connection) -> Vec<MyPhotosRule> {
    let mut stmt = match conn.prepare("SELECT value FROM settings WHERE key = ?1") {
        Ok(stmt) => stmt,
        Err(err) => {
            log::warn!(
                "[my-photos.rules] failed to prepare settings query: {}",
                err
            );
            return Vec::new();
        }
    };

    let raw = stmt
        .query_row(params!["my_photos_rules"], |row| row.get::<_, String>(0))
        .unwrap_or_else(|_| "[]".to_string());

    match serde_json::from_str::<Vec<MyPhotosRule>>(&raw) {
        Ok(rules) => rules,
        Err(err) => {
            log::warn!("[my-photos.rules] failed to parse settings value: {}", err);
            Vec::new()
        }
    }
}

fn rule_matches_asset(rule: &MyPhotosRule, camera: &str, day: &str, today: &str) -> bool {
    let rule_camera = rule.camera.trim();
    if rule_camera.is_empty() || rule_camera != camera {
        return false;
    }

    let Some(start_day) = normalize_date_only(&rule.start_date) else {
        return false;
    };

    if day < start_day.as_str() {
        return false;
    }

    if rule.end_date_current {
        return day <= today;
    }

    let Some(end_day) = rule.end_date.as_deref().and_then(normalize_date_only) else {
        return false;
    };

    if end_day < start_day {
        return false;
    }

    day <= end_day.as_str()
}

pub(crate) fn live_photo_visibility_filter(alias: &str) -> String {
    format!("(UPPER(COALESCE({alias}.asset_type,''))<>'VIDEO' OR NOT EXISTS (
        SELECT 1 FROM assets photo
        WHERE photo.live_photo_video_id={alias}.id
          AND photo.account_id={alias}.account_id
          AND photo.id<>{alias}.id
          AND UPPER(COALESCE(photo.asset_type,''))='IMAGE'))")
}

/// Predicate over the unaliased `assets` table selecting the assets shown in
/// browsable views: hides stack secondaries, Live Photo motion halves and
/// trashed items.
pub(crate) fn timeline_visibility_filter() -> String {
    format!("COALESCE(is_stack_secondary,0)=0 AND {} AND id NOT IN (SELECT t.asset_id FROM trashed_assets t JOIN assets owner ON owner.id=t.asset_id AND owner.account_id=t.account_id)", live_photo_visibility_filter("assets"))
}

/// Build the optional `AND <id_column> IN (SELECT id FROM assets WHERE ...)`
/// fragment plus its bind parameters for the given criteria. The fragment is
/// self-contained (always selects from the `assets` table) so it can be appended
/// to any query regardless of its FROM/JOIN structure. `id_column` is the asset
/// id column reference in the outer query (e.g. "id" or "a.id").
///
/// `start_index` is the number of the first `?N` placeholder this fragment may
/// use; it MUST equal one past the highest positional placeholder already in the
/// outer query (e.g. a query ending in `LIMIT ?2 OFFSET ?3` passes
/// `start_index = 4`). Explicit numbering is required because the fragment is
/// spliced into the middle of the query (before any trailing `LIMIT`/`OFFSET`):
/// bare `?` placeholders would be numbered by text position and collide with the
/// trailing `?N`. The returned params MUST be bound after the outer query's
/// positional params so binding order matches the assigned numbers.
fn criteria_filter(
    conn: &Connection,
    criteria: Option<&AssetFilterCriteria>,
    id_column: &str,
    start_index: usize,
    deleted_view: bool,
) -> (String, DynParams) {
    let mut params: DynParams = Vec::new();
    let stack_filter = if deleted_view { "1=1".to_string() } else { timeline_visibility_filter() };
    let Some(criteria) = criteria.filter(|c| !c.is_empty()) else {
        return (format!(" AND {id_column} IN (SELECT id FROM assets WHERE {stack_filter})"), params);
    };

    let mut conditions: Vec<String> = vec![stack_filter.into()];
    let mut next_index = start_index;

    if let Some(rating) = criteria.rating {
        if (1..=5).contains(&rating) {
            let op = match criteria.rating_mode.as_deref() {
                Some("gte") => ">=",
                Some("lte") => "<=",
                _ => "=",
            };
            conditions.push(format!("COALESCE(rating, 0) {} ?{}", op, next_index));
            params.push(Box::new(rating));
            next_index += 1;
        }
    }

    if criteria.favorite_only == Some(true) {
        conditions.push("is_favorite = 1".to_string());
    }

    if criteria.my_photos_only == Some(true) {
        let rules = load_my_photos_rules(conn);
        let mut rule_conditions: Vec<String> = Vec::new();
        let mut valid_rule_count = 0usize;

        for rule in rules {
            let camera = rule.camera.trim();
            let Some(start_day) = normalize_date_only(&rule.start_date) else {
                continue;
            };
            if camera.is_empty() {
                continue;
            }

            let end_day = if rule.end_date_current {
                None
            } else {
                let Some(end_day) = rule.end_date.as_deref().and_then(normalize_date_only) else {
                    continue;
                };
                if end_day < start_day {
                    continue;
                }
                Some(end_day)
            };

            let mut clause = format!(
                "(camera = ?{} AND file_created_at IS NOT NULL AND substr(file_created_at, 1, 10) >= ?{}",
                next_index,
                next_index + 1
            );
            params.push(Box::new(camera.to_string()));
            params.push(Box::new(start_day.clone()));
            next_index += 2;

            if rule.end_date_current {
                clause.push_str(" AND substr(file_created_at, 1, 10) <= date('now', 'localtime'))");
            } else if let Some(end_day) = end_day {
                clause.push_str(&format!(
                    " AND substr(file_created_at, 1, 10) <= ?{})",
                    next_index
                ));
                params.push(Box::new(end_day));
                next_index += 1;
            }

            valid_rule_count += 1;
            rule_conditions.push(clause);
        }

        if rule_conditions.is_empty() {
            log::warn!("[my-photos.filter] active but no valid rules found; forcing empty result");
            conditions.push("0=1".to_string());
        } else {
            log::warn!(
                "[my-photos.filter] active with {} valid rules",
                valid_rule_count
            );
            conditions.push(format!("({})", rule_conditions.join(" OR ")));
        }
    }

    match criteria.media_type.as_deref().map(str::trim) {
        Some("video") => conditions.push(video_predicate()),
        Some("raw") => conditions.push(format!(
            "(NOT {} AND {})",
            video_predicate(),
            raw_predicate()
        )),
        Some("photo") => conditions.push(format!(
            "(NOT {} AND NOT {})",
            video_predicate(),
            raw_predicate()
        )),
        Some("photo_raw") => conditions.push(format!("NOT {}", video_predicate())),
        _ => {}
    }

    if let Some(camera) = criteria.camera.as_deref().map(str::trim) {
        if !camera.is_empty() {
            conditions.push(format!("camera = ?{}", next_index));
            params.push(Box::new(camera.to_string()));
            next_index += 1;
        }
    }

    if let Some(person_id) = criteria.person_id.as_deref().map(str::trim) {
        if !person_id.is_empty() {
            conditions.push(format!(
                "id IN (SELECT asset_id FROM asset_people WHERE person_id = ?{})",
                next_index
            ));
            params.push(Box::new(person_id.to_string()));
            next_index += 1;
        }
    }

    if let Some(account_id) = criteria.account_id.as_deref().map(str::trim) {
        if !account_id.is_empty() {
            // `account_id` exists on several tables (assets, album_assets), so in
            // JOIN contexts it must be qualified with the assets table alias
            // derived from `id_column` (e.g. "a.id" -> "a.") to avoid an
            // ambiguous-column SQL error.
            let prefix = id_column
                .rsplit_once('.')
                .map(|(alias, _)| format!("{alias}."))
                .unwrap_or_default();
            conditions.push(format!("{prefix}account_id = ?{}", next_index));
            params.push(Box::new(account_id.to_string()));
            next_index += 1;
        }
    }

    match criteria.album_membership.as_deref().map(str::trim) {
        Some("in_album") => {
            log::info!("[album-membership.filter] restricting to assets in an album");
            conditions.push("id IN (SELECT asset_id FROM album_assets)".to_string());
        }
        Some("not_in_album") => {
            log::info!("[album-membership.filter] restricting to assets not in any album");
            conditions.push("id NOT IN (SELECT asset_id FROM album_assets)".to_string());
        }
        _ => {}
    }

    if let Some(query) = criteria.query.as_deref().map(str::trim) {
        if !query.is_empty() {
            let (query_conditions, query_params) = metadata_search::metadata_query_conditions(
                query,
                next_index,
                &video_predicate(),
                &raw_predicate(),
            );
            next_index += query_params.len();
            conditions.extend(query_conditions);
            params.extend(query_params);
        }
    }

    let _ = next_index;

    if conditions.is_empty() {
        return (String::new(), Vec::new());
    }

    let fragment = format!(
        " AND {} IN (SELECT id FROM assets WHERE {})",
        id_column,
        conditions.join(" AND ")
    );
    (fragment, params)
}

/// Default ordered list of navigation menu items that can be toggled in the
/// sidebar. `settings` is intentionally excluded because it must always remain
/// reachable. Keep these keys in sync with the frontend `AppPage` values.
pub fn default_menu_items() -> Vec<String> {
    [
        "photos",
        "albums",
        "calendar",
        "folders",
        "phonePhotos",
        "people",
        "maps",
        "favorites",
        "deleted",
    ]
    .iter()
    .map(|item| item.to_string())
    .collect()
}

fn default_menu_items_json() -> String {
    serde_json::to_string(&default_menu_preferences()).unwrap_or_else(|_| "[]".to_string())
}

fn default_menu_preferences() -> Vec<MenuItemPreference> {
    default_menu_items()
        .into_iter()
        .map(|key| MenuItemPreference {
            group: if matches!(key.as_str(), "people" | "maps" | "favorites" | "deleted") {
                "library".into()
            } else {
                "main".into()
            },
            key,
        })
        .collect()
}

fn parse_menu_preferences(raw: &str) -> Vec<MenuItemPreference> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredItem {
        Key(String),
        Preference(MenuItemPreference),
    }

    let Ok(stored) = serde_json::from_str::<Vec<StoredItem>>(raw) else {
        return default_menu_preferences();
    };
    let defaults = default_menu_preferences();
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for item in stored {
        let preference = match item {
            StoredItem::Key(key) => defaults.iter().find(|item| item.key == key).cloned(),
            StoredItem::Preference(mut preference) => {
                if !matches!(preference.group.as_str(), "main" | "library") {
                    preference.group = defaults
                        .iter()
                        .find(|item| item.key == preference.key)
                        .map(|item| item.group.clone())
                        .unwrap_or_else(|| "main".into());
                }
                Some(preference)
            }
        };
        if let Some(preference) = preference {
            if defaults.iter().any(|item| item.key == preference.key)
                && seen.insert(preference.key.clone())
            {
                result.push(preference);
            }
        }
    }
    result
}

fn migrate_browsing_menu(conn: &Connection) -> Result<(), String> {
    let migrated: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key='browsing_menu_migrated')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if migrated {
        return Ok(());
    }
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key='menu_items'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let mut items = parse_menu_preferences(&raw);
    for name in ["people", "maps"] {
        if !items.iter().any(|item| item.key == name) {
            items.push(MenuItemPreference {
                key: name.into(),
                group: "library".into(),
            });
        }
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE settings SET value=?1 WHERE key='menu_items'",
        [serde_json::to_string(&items).map_err(|error| error.to_string())?],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO settings(key,value) VALUES('browsing_menu_migrated','true')",
        [],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    log::info!("[browsing:menu] added People and Maps to existing navigation");
    Ok(())
}

/// Adds the Phone Photos entry to navigation menus saved before the page existed.
/// Runs once so a user who later hides the item does not get it back.
fn migrate_phone_photos_menu(conn: &Connection) -> Result<(), String> {
    let migrated: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key='phone_photos_menu_migrated')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if migrated {
        return Ok(());
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='menu_items'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    if let Some(raw) = raw {
        let mut items = parse_menu_preferences(&raw);
        if !items.iter().any(|item| item.key == "phonePhotos") {
            let position = items
                .iter()
                .position(|item| item.key == "folders")
                .map(|index| index + 1)
                .unwrap_or(items.len());
            items.insert(
                position,
                MenuItemPreference {
                    key: "phonePhotos".into(),
                    group: "main".into(),
                },
            );
            tx.execute(
                "UPDATE settings SET value=?1 WHERE key='menu_items'",
                [serde_json::to_string(&items).map_err(|error| error.to_string())?],
            )
            .map_err(|error| error.to_string())?;
            log::info!("[phone_photos:menu] added Phone Photos to existing navigation");
        }
    }
    tx.execute(
        "INSERT INTO settings(key,value) VALUES('phone_photos_menu_migrated','true')",
        [],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(())
}

fn normalize_locale(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "en-CA".to_string();
    }

    let normalized = trimmed.replace('_', "-").to_ascii_lowercase();
    if normalized.starts_with("fr") {
        "fr-CA".to_string()
    } else {
        "en-CA".to_string()
    }
}

fn detect_system_locale() -> String {
    let locale_hint = std::env::var("LC_ALL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("LC_MESSAGES")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("LANG")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| "en-CA".to_string());

    normalize_locale(&locale_hint)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncState {
    pub id: String,
    pub total_assets: i32,
    pub processed_assets: i32,
    pub is_syncing: bool,
    pub last_sync_completed_at: Option<String>,
    pub last_checked_at: Option<String>,
    pub check_status: String, // idle, checking, error
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingMutation {
    pub id: i64,
    pub asset_id: String,
    pub account_id: String,
    pub kind: String,
    pub payload_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSavedAsset {
    pub id: i64,
    pub asset_id: String,
    pub album_id: Option<String>,
    pub local_path: String,
    pub file_name: String,
    pub source_kind: String,
    pub last_known_mtime_ms: Option<i64>,
    pub last_known_size_bytes: Option<i64>,
    pub last_scanned_at: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSavedAssetChange {
    pub id: i64,
    pub asset_id: String,
    pub local_path: String,
    pub file_name: String,
    pub change_kind: String,
    pub details_json: String,
    pub detected_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetSummaryExtended {
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub stack: Option<crate::services::immich_client::AssetStack>,
    pub id: String,
    pub original_file_name: String,
    pub description: Option<String>,
    pub original_path: Option<String>,
    pub file_created_at: Option<String>,
    pub checksum: Option<String>,
    pub r#type: Option<String>,
    pub duration: Option<String>,
    #[serde(default)]
    pub live_photo_video_id: Option<String>,
    pub is_favorite: bool,
    pub is_archived: bool,
    pub visibility: Option<String>,
    pub rating: Option<i32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumbhash: Option<String>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub file_size_bytes: Option<i64>,
    pub file_extension: Option<String>,
    pub people: Option<String>,
    pub tags: Option<String>,
    pub exif_info_json: Option<String>,
    pub is_my_photo: bool,
    pub thumbnail_local: bool,
    pub preview_local: bool,
    pub full_resolution_local: bool,
    /// Locally-generated id of the account this asset was synced from.
    #[serde(default)]
    pub account_id: String,
    /// Display name (or email) of the owning account, for the info panel.
    #[serde(default)]
    pub account_name: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedAssetOwnership {
    pub account_id: String,
    pub owner_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAlbumSummary {
    pub id: String,
    pub album_name: String,
    pub album_thumbnail_asset_id: Option<String>,
    pub owner_id: String,
    pub shared: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub asset_count: Option<u32>,
    pub owner_name: Option<String>,
    pub owner_email: Option<String>,
    pub description: Option<String>,
    pub saved_local_folder_path: Option<String>,
    /// Locally-generated id of the account this album was synced from.
    #[serde(default)]
    pub account_id: String,
}

/// A locally-registered Immich account. The app supports multiple accounts
/// (potentially on different servers) signed in simultaneously; one is marked
/// as the primary account. The locally-generated `id` is used to scope every
/// cached row to its owning account because server-side ids (assets, albums)
/// can collide across different servers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// Locally-generated UUID (collision-safe across servers).
    pub id: String,
    pub server_url: String,
    /// The Immich user id on `server_url`.
    pub user_id: String,
    pub user_name: Option<String>,
    pub user_email: Option<String>,
    /// One of: "api_key", "oauth", "password".
    pub auth_type: String,
    /// Secret credential (API key or session token). Never serialized to the
    /// frontend.
    #[serde(skip_serializing)]
    pub token: String,
    pub is_primary: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl Account {
    /// True when this account authenticates via the Immich session cookie
    /// (OAuth / password sessions) rather than the `x-api-key` header.
    pub fn uses_cookie_auth(&self) -> bool {
        self.auth_type != "api_key"
    }
}

pub struct Database {
    db_path: PathBuf,
}

impl Database {
    #[cfg(test)]
    pub(crate) fn test_database(path: PathBuf) -> Result<Self, String> {
        let db = Self { db_path: path };
        db.init()?;
        Ok(db)
    }

    pub fn new() -> Result<Self, String> {
        let mut app_dir = dirs_home().ok_or_else(|| "cannot resolve home directory".to_string())?;
        app_dir.push(".config");
        app_dir.push("immich-local-app");
        fs::create_dir_all(&app_dir).map_err(|err| err.to_string())?;

        let db_path = app_dir.join("db.sqlite");
        let db = Self { db_path };
        db.init()?;
        Ok(db)
    }

    fn init(&self) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS assets (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL DEFAULT '',
                original_file_name TEXT NOT NULL,
                description TEXT,
                original_path TEXT,
                file_created_at TEXT,
                checksum TEXT,
                updated_at INTEGER NOT NULL,
                asset_type TEXT,
                duration TEXT,
                is_favorite BOOLEAN DEFAULT 0,
                is_archived BOOLEAN DEFAULT 0,
                visibility TEXT,
                rating INTEGER,
                width INTEGER,
                height INTEGER,
                thumbhash TEXT,
                camera TEXT,
                lens TEXT,
                file_size_bytes INTEGER,
                file_extension TEXT,
                people TEXT,
                tags TEXT,
                exif_info_json TEXT
            );
            CREATE TABLE IF NOT EXISTS trashed_assets (
                asset_id TEXT NOT NULL,
                account_id TEXT NOT NULL,
                PRIMARY KEY (asset_id, account_id)
            );
            CREATE TABLE IF NOT EXISTS albums (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL DEFAULT '',
                album_name TEXT NOT NULL,
                album_thumbnail_asset_id TEXT,
                owner_id TEXT NOT NULL,
                shared BOOLEAN DEFAULT 0,
                created_at TEXT,
                updated_at TEXT,
                start_date TEXT,
                end_date TEXT,
                asset_count INTEGER,
                owner_name TEXT,
                owner_email TEXT,
                description TEXT,
                saved_local_folder_path TEXT
            );
            CREATE TABLE IF NOT EXISTS album_assets (
                album_id TEXT NOT NULL,
                asset_id TEXT NOT NULL,
                account_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (album_id, asset_id)
            );
            CREATE TABLE IF NOT EXISTS people (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL DEFAULT '',
                name TEXT,
                is_hidden BOOLEAN DEFAULT 0,
                thumbnail_path TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS asset_people (
                asset_id TEXT NOT NULL,
                person_id TEXT NOT NULL,
                account_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (asset_id, person_id)
            );
            CREATE TABLE IF NOT EXISTS sync_state (
                id TEXT PRIMARY KEY,
                total_assets INTEGER NOT NULL,
                processed_assets INTEGER NOT NULL DEFAULT 0,
                is_syncing BOOLEAN DEFAULT 0,
                last_sync_completed_at TEXT,
                last_checked_at TEXT,
                check_status TEXT DEFAULT 'idle',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                server_url TEXT NOT NULL,
                user_id TEXT NOT NULL,
                user_name TEXT,
                user_email TEXT,
                auth_type TEXT NOT NULL,
                token TEXT NOT NULL,
                is_primary BOOLEAN NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ism_providers (
                server_url TEXT PRIMARY KEY,
                base_url TEXT NOT NULL,
                client_token TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS account_preferences (
                account_id TEXT PRIMARY KEY,
                folders_base_directory TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS recent_albums (
                account_id TEXT NOT NULL,
                album_id TEXT NOT NULL,
                last_used_at TEXT NOT NULL,
                PRIMARY KEY (account_id, album_id)
            );
            CREATE INDEX IF NOT EXISTS idx_recent_albums_last_used
                ON recent_albums(last_used_at DESC);
            CREATE TABLE IF NOT EXISTS pending_mutations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_id TEXT NOT NULL,
                account_id TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_saved_assets (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_id TEXT NOT NULL,
                album_id TEXT,
                local_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                last_known_mtime_ms INTEGER,
                last_known_size_bytes INTEGER,
                last_scanned_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                UNIQUE(asset_id, local_path)
            );
            CREATE INDEX IF NOT EXISTS idx_local_saved_assets_asset_id
                ON local_saved_assets(asset_id);
            CREATE INDEX IF NOT EXISTS idx_local_saved_assets_local_path
                ON local_saved_assets(local_path);
            CREATE TABLE IF NOT EXISTS ism_local_files (
                asset_id TEXT NOT NULL,
                server_url TEXT NOT NULL,
                group_id TEXT NOT NULL,
                role TEXT NOT NULL,
                local_path TEXT NOT NULL UNIQUE,
                root_id TEXT NOT NULL,
                remote_path TEXT NOT NULL,
                folder TEXT NOT NULL,
                revision TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                sha256 TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ism_local_deletion_requests (
                change_id INTEGER PRIMARY KEY,
                asset_id TEXT NOT NULL,
                server_url TEXT NOT NULL,
                root_id TEXT NOT NULL,
                remote_path TEXT NOT NULL,
                expected_revision TEXT
            );
            CREATE TABLE IF NOT EXISTS ism_local_deletion_bindings (
                change_id INTEGER PRIMARY KEY,
                instance_id TEXT NOT NULL,
                base_url TEXT NOT NULL,
                credential_hash TEXT NOT NULL,
                request_key TEXT
            );
            CREATE TABLE IF NOT EXISTS ism_upload_jobs (
                job_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                server_url TEXT NOT NULL,
                asset_id TEXT,
                idempotency_key TEXT NOT NULL UNIQUE,
                request_json TEXT NOT NULL,
                local_paths_json TEXT NOT NULL,
                upload_id TEXT,
                operation_id TEXT,
                final_root_id TEXT,
                final_path TEXT,
                state TEXT NOT NULL DEFAULT 'active',
                error TEXT,
                next_check_at INTEGER NOT NULL DEFAULT 0,
                waiting_since INTEGER,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
            );
            CREATE TABLE IF NOT EXISTS ism_operations (
                idempotency_key TEXT PRIMARY KEY,
                server_url TEXT NOT NULL,
                label TEXT NOT NULL,
                dedupe_key TEXT UNIQUE,
                asset_id TEXT,
                request_json TEXT NOT NULL,
                operation_id TEXT,
                status TEXT NOT NULL DEFAULT 'submitting',
                error TEXT,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
            );
            CREATE TABLE IF NOT EXISTS local_saved_asset_changes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_id TEXT NOT NULL,
                local_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                change_kind TEXT NOT NULL,
                details_json TEXT NOT NULL,
                detected_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                resolved_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_local_saved_asset_changes_asset_id
                ON local_saved_asset_changes(asset_id);
            CREATE INDEX IF NOT EXISTS idx_local_saved_asset_changes_unresolved
                ON local_saved_asset_changes(resolved_at, detected_at DESC);
            UPDATE local_saved_asset_changes SET resolved_at = NULL
            WHERE resolved_at IS NOT NULL
              AND EXISTS (SELECT 1 FROM ism_local_deletion_requests r
                          WHERE r.change_id = local_saved_asset_changes.id);
            ",
        )
        .map_err(|err| err.to_string())?;

        let conn = self.open()?;
        let mut stmt = conn
            .prepare("PRAGMA table_info(ism_local_deletion_bindings)")
            .map_err(|err| err.to_string())?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        drop(stmt);
        if !columns.iter().any(|column| column == "request_key") {
            conn.execute(
                "ALTER TABLE ism_local_deletion_bindings ADD COLUMN request_key TEXT",
                [],
            )
            .map_err(|err| format!("Cannot migrate ISM deletion identity: {err}"))?;
        }
        let mut stmt = conn
            .prepare("PRAGMA table_info(ism_local_deletion_requests)")
            .map_err(|err| err.to_string())?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        drop(stmt);
        if !columns.iter().any(|column| column == "expected_revision") {
            conn.execute(
                "ALTER TABLE ism_local_deletion_requests ADD COLUMN expected_revision TEXT",
                [],
            )
            .map_err(|err| format!("Cannot migrate ISM deletion retry state: {err}"))?;
        }
        let mut stmt = conn
            .prepare("PRAGMA table_info(ism_providers)")
            .map_err(|err| err.to_string())?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        drop(stmt);
        for column in ["import_root_id", "import_path"] {
            if !columns.iter().any(|existing| existing == column) {
                conn.execute(
                    &format!("ALTER TABLE ism_providers ADD COLUMN {column} TEXT"),
                    [],
                )
                .map_err(|err| format!("Cannot migrate ISM import folder: {err}"))?;
            }
        }

        // Add missing columns to sync_state if they don't exist (migration)
        let conn = self.open()?;

        // Check if last_checked_at column exists
        let has_last_checked = conn
            .prepare("PRAGMA table_info(sync_state)")
            .ok()
            .and_then(|mut stmt| {
                let mut has_col = false;
                let _ = stmt.query_map([], |row| {
                    let col_name: String = row.get(1)?;
                    if col_name == "last_checked_at" {
                        has_col = true;
                    }
                    Ok(())
                });
                Some(has_col)
            })
            .unwrap_or(false);

        if !has_last_checked {
            let _ = conn.execute("ALTER TABLE sync_state ADD COLUMN last_checked_at TEXT", []);
        }

        // Check if check_status column exists
        let has_check_status = conn
            .prepare("PRAGMA table_info(sync_state)")
            .ok()
            .and_then(|mut stmt| {
                let mut has_col = false;
                let _ = stmt.query_map([], |row| {
                    let col_name: String = row.get(1)?;
                    if col_name == "check_status" {
                        has_col = true;
                    }
                    Ok(())
                });
                Some(has_col)
            })
            .unwrap_or(false);

        if !has_check_status {
            let _ = conn.execute(
                "ALTER TABLE sync_state ADD COLUMN check_status TEXT DEFAULT 'idle'",
                [],
            );
        }

        // Add missing columns to assets table if they don't exist (migration)
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("PRAGMA table_info(assets)")
            .map_err(|err| err.to_string())?;
        let mut columns = Vec::new();
        stmt.query_map([], |row| {
            let col_name: String = row.get(1)?;
            columns.push(col_name);
            Ok(())
        })
        .map_err(|err| err.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;

        drop(stmt);

        // List of columns that might be missing
        let required_columns = vec![
            ("asset_type", "TEXT"),
            ("description", "TEXT"),
            ("original_path", "TEXT"),
            ("camera", "TEXT"),
            ("lens", "TEXT"),
            ("file_size_bytes", "INTEGER"),
            ("file_extension", "TEXT"),
            ("people", "TEXT"),
            ("tags", "TEXT"),
            ("width", "INTEGER"),
            ("height", "INTEGER"),
            ("thumbhash", "TEXT"),
            ("exif_info_json", "TEXT"),
            ("thumbnail_local", "BOOLEAN DEFAULT 0"),
            ("preview_local", "BOOLEAN DEFAULT 0"),
            ("full_resolution_local", "BOOLEAN DEFAULT 0"),
            ("is_stack_secondary", "BOOLEAN DEFAULT 0"),
            ("live_photo_video_id", "TEXT"),
            ("owner_id", "TEXT"),
        ];

        for (col_name, col_type) in required_columns {
            if !columns.contains(&col_name.to_string()) {
                let alter_sql = format!("ALTER TABLE assets ADD COLUMN {} {}", col_name, col_type);
                conn.execute(&alter_sql, [])
                    .map_err(|err| format!("[db:migration] {col_name}: {err}"))?;
                if col_name == "live_photo_video_id" {
                    log::info!("[live-photo:migration] added cached pairing column; refresh existing assets with Force Full Sync");
                }
            }
        }
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("PRAGMA table_info(albums)")
            .map_err(|err| err.to_string())?;
        let mut album_columns = Vec::new();
        stmt.query_map([], |row| {
            let col_name: String = row.get(1)?;
            album_columns.push(col_name);
            Ok(())
        })
        .map_err(|err| err.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;

        drop(stmt);

        if !album_columns.contains(&"saved_local_folder_path".to_string()) {
            let _ = conn.execute(
                "ALTER TABLE albums ADD COLUMN saved_local_folder_path TEXT",
                [],
            );
        }

        // Multi-account: ensure every library table carries an `account_id`
        // scoping column so cached rows can be attributed to the account they
        // were synced from. Existing rows are backfilled to the primary account
        // below (after the legacy-account migration runs).
        for table in [
            "assets",
            "albums",
            "album_assets",
            "people",
            "asset_people",
            "pending_mutations",
        ] {
            self.ensure_account_id_column(&conn, table);
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_assets_live_photo ON assets(account_id, live_photo_video_id)",
            [],
        )
        .map_err(|err| format!("[live-photo:migration] index creation failed: {err}"))?;
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_assets_account_id ON assets(account_id)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_albums_account_id ON albums(account_id)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_album_assets_account_id ON album_assets(account_id)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_people_account_id ON people(account_id)",
            [],
        );

        // Initialize default settings if not exist
        let conn = self.open()?;
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('live_photo_autoplay', 'true')",
            [],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('user_local_folder_path', '')",
            [],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('menu_items', ?1)",
            params![default_menu_items_json()],
        )
        .map_err(|err| err.to_string())?;
        migrate_browsing_menu(&conn)?;
        migrate_phone_photos_menu(&conn)?;
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('my_photos_rules', '[]')",
            [],
        )
        .map_err(|err| err.to_string())?;
        let default_locale = detect_system_locale();
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('locale', ?1)",
            params![default_locale],
        )
        .map_err(|err| err.to_string())?;

        // Promote any legacy single-account credentials into the accounts table.
        if let Err(err) = self.migrate_legacy_account_if_needed() {
            log::warn!("[accounts] legacy migration failed: {}", err);
        }

        // Attribute any pre-multi-account cached rows (account_id = '') to the
        // primary account so an existing library is preserved without forcing a
        // full re-sync on upgrade.
        if let Err(err) = self.backfill_account_id_to_primary() {
            log::warn!("[accounts] account_id backfill failed: {}", err);
        }

        Ok(())
    }

    /// Add an `account_id TEXT NOT NULL DEFAULT ''` column to `table` if it does
    /// not already exist. Used to migrate pre-multi-account databases.
    fn ensure_account_id_column(&self, conn: &Connection, table: &str) {
        let has_column = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .ok()
            .and_then(|mut stmt| {
                let mut found = false;
                let _ = stmt.query_map([], |row| {
                    let col_name: String = row.get(1)?;
                    if col_name == "account_id" {
                        found = true;
                    }
                    Ok(())
                });
                Some(found)
            })
            .unwrap_or(false);

        if !has_column {
            let sql = format!("ALTER TABLE {table} ADD COLUMN account_id TEXT NOT NULL DEFAULT ''");
            if let Err(err) = conn.execute(&sql, []) {
                log::warn!("[accounts] failed to add account_id to {table}: {err}");
            } else {
                log::info!("[accounts] added account_id column to {table}");
            }
        }
    }

    /// Backfill cached library rows that have no account attribution
    /// (`account_id = ''`) to the primary account. No-op when there are no such
    /// rows or no primary account exists yet.
    fn backfill_account_id_to_primary(&self) -> Result<(), String> {
        let Some(primary) = self.get_primary_account()? else {
            return Ok(());
        };

        let conn = self.open()?;
        let mut total = 0usize;
        for table in [
            "assets",
            "albums",
            "album_assets",
            "people",
            "asset_people",
            "pending_mutations",
        ] {
            let updated = conn
                .execute(
                    &format!("UPDATE {table} SET account_id = ?1 WHERE account_id = ''"),
                    params![primary.id],
                )
                .map_err(|err| err.to_string())?;
            total += updated;
        }
        if total > 0 {
            log::info!(
                "[accounts] backfilled {total} cached rows to primary account id={}",
                primary.id
            );
        }
        Ok(())
    }

    pub fn save_auth_credentials(&self, server_url: &str, api_key: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('server_url', ?1)",
            params![server_url],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('api_key', ?1)",
            params![api_key],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Returns the persisted auth credentials as `(server_url, token, is_oauth)`.
    /// `is_oauth` is `true` when the stored token is an Immich OAuth session
    /// token (key `oauth_token`) and `false` when it is an API key (key
    /// `api_key`). The caller must use this flag to pick the correct
    /// authentication mechanism: OAuth session tokens authenticate via the
    /// session cookie, API keys via the `x-api-key` header.
    pub fn get_auth_credentials(&self) -> Result<Option<(String, String, bool)>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("SELECT value FROM settings WHERE key = ?1")
            .map_err(|err| err.to_string())?;

        let server_url = stmt
            .query_row(params!["server_url"], |row| row.get::<_, String>(0))
            .ok();

        // Prefer an OAuth session token; fall back to an API key.
        let oauth_token = stmt
            .query_row(params!["oauth_token"], |row| row.get::<_, String>(0))
            .ok()
            .filter(|value| !value.is_empty());

        let (token, is_oauth) = match oauth_token {
            Some(token) => (Some(token), true),
            None => (
                stmt.query_row(params!["api_key"], |row| row.get::<_, String>(0))
                    .ok()
                    .filter(|value| !value.is_empty()),
                false,
            ),
        };

        match (server_url, token) {
            (Some(url), Some(key)) if !url.is_empty() && !key.is_empty() => {
                Ok(Some((url, key, is_oauth)))
            }
            _ => Ok(None),
        }
    }

    pub fn clear_auth_credentials(&self) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "DELETE FROM settings WHERE key IN ('server_url', 'api_key', 'oauth_token')",
            [],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Clear all locally cached library data for sign-out while preserving
    /// user preferences/settings. This removes cached assets, albums, people,
    /// sync state, pending offline mutations, and auth/user identity keys.
    pub fn clear_local_library_cache(&self) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;

        tx.execute("DELETE FROM asset_people", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM album_assets", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM pending_mutations", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM trashed_assets", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM people", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM albums", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM assets", [])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM sync_state", [])
            .map_err(|err| err.to_string())?;
        tx.execute(
            "DELETE FROM settings WHERE key IN ('server_url', 'api_key', 'oauth_token', 'user_id', 'user_name')",
            [],
        )
        .map_err(|err| err.to_string())?;

        // Reset AUTOINCREMENT for pending mutation ids.
        tx.execute(
            "DELETE FROM sqlite_sequence WHERE name = 'pending_mutations'",
            [],
        )
        .map_err(|err| err.to_string())?;

        tx.commit().map_err(|err| err.to_string())
    }

    pub fn save_oauth_token(&self, server_url: &str, access_token: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('server_url', ?1)",
            params![server_url],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('oauth_token', ?1)",
            params![access_token],
        )
        .map_err(|err| err.to_string())?;

        // Clear any old API key
        conn.execute("DELETE FROM settings WHERE key = 'api_key'", [])
            .map_err(|err| err.to_string())?;

        Ok(())
    }

    /// Persist the authenticated user's identity so the app can restore a
    /// session and render the UI while offline (without contacting the server).
    pub fn save_user_info(&self, user_id: &str, user_name: Option<&str>) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('user_id', ?1)",
            params![user_id],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('user_name', ?1)",
            params![user_name.unwrap_or("")],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Returns the cached `(user_id, user_name)` for offline session restore, or
    /// `None` when no user identity has been persisted yet.
    pub fn get_user_info(&self) -> Result<Option<(String, Option<String>)>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("SELECT value FROM settings WHERE key = ?1")
            .map_err(|err| err.to_string())?;

        let user_id = stmt
            .query_row(params!["user_id"], |row| row.get::<_, String>(0))
            .ok()
            .filter(|value| !value.is_empty());

        let user_name = stmt
            .query_row(params!["user_name"], |row| row.get::<_, String>(0))
            .ok()
            .filter(|value| !value.is_empty());

        Ok(user_id.map(|id| (id, user_name)))
    }

    // ----- Multi-account registry ------------------------------------------

    fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
        Ok(Account {
            id: row.get(0)?,
            server_url: row.get(1)?,
            user_id: row.get(2)?,
            user_name: row.get(3)?,
            user_email: row.get(4)?,
            auth_type: row.get(5)?,
            token: row.get(6)?,
            is_primary: row.get::<_, i64>(7)? != 0,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        })
    }

    const ACCOUNT_COLUMNS: &'static str =
        "id, server_url, user_id, user_name, user_email, auth_type, token, is_primary, created_at, updated_at";

    /// Insert (or update, when the same `(server_url, user_id)` already exists)
    /// an account and return the persisted record. The first account created is
    /// automatically marked primary.
    pub fn upsert_account(
        &self,
        server_url: &str,
        user_id: &str,
        user_name: Option<&str>,
        user_email: Option<&str>,
        auth_type: &str,
        token: &str,
    ) -> Result<Account, String> {
        let normalized_url = server_url.trim_end_matches('/').to_string();

        if let Some(existing) = self.find_account_by_user(&normalized_url, user_id)? {
            // Refresh credentials/identity for an already-registered account.
            let conn = self.open()?;
            conn.execute(
                "UPDATE accounts SET user_name = ?2, user_email = ?3, auth_type = ?4, token = ?5, \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
                params![existing.id, user_name, user_email, auth_type, token],
            )
            .map_err(|err| err.to_string())?;
            return self
                .get_account(&existing.id)?
                .ok_or_else(|| "account vanished after update".to_string());
        }

        let is_primary = self.count_accounts()? == 0;
        let id = uuid::Uuid::new_v4().to_string();
        let conn = self.open()?;
        conn.execute(
            "INSERT INTO accounts (id, server_url, user_id, user_name, user_email, auth_type, token, is_primary, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![
                id,
                normalized_url,
                user_id,
                user_name,
                user_email,
                auth_type,
                token,
                if is_primary { 1 } else { 0 }
            ],
        )
        .map_err(|err| err.to_string())?;

        log::info!(
            "[accounts] registered account id={} user_id={} primary={}",
            id,
            user_id,
            is_primary
        );

        self.get_account(&id)?
            .ok_or_else(|| "account vanished after insert".to_string())
    }

    /// Update only the stored secret token for an account (e.g. after an OAuth
    /// session is refreshed on restore).
    pub fn update_account_token(&self, id: &str, token: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE accounts SET token = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
            params![id, token],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Change an endpoint without replacing the account or its cached library.
    pub fn update_account_server_url(&self, id: &str, server_url: &str) -> Result<Account, String> {
        let url = reqwest::Url::parse(server_url.trim())
            .map_err(|_| "Enter a valid HTTP or HTTPS server URL.".to_string())?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Use an HTTP or HTTPS server URL without credentials, a query, or a fragment.".into());
        }
        let normalized_url = url.as_str().trim_end_matches('/');
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let sql = format!("SELECT {} FROM accounts WHERE id = ?1", Self::ACCOUNT_COLUMNS);
        let account = tx.query_row(&sql, params![id], Self::row_to_account)
            .optional()
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("account not found: {id}"))?;
        let duplicate: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE rtrim(server_url, '/') = ?1 AND user_id = ?2 AND id <> ?3)",
            params![normalized_url, account.user_id, id],
            |row| row.get(0),
        ).map_err(|err| err.to_string())?;
        if duplicate {
            return Err("This user already has an account at that server URL.".into());
        }
        tx.execute(
            "UPDATE accounts SET server_url = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
            params![id, normalized_url],
        ).map_err(|err| err.to_string())?;

        // Session restore still reads the legacy settings. Keep them aligned
        // with the primary account, including when a different account was
        // originally used to sign in.
        let sql = format!("SELECT {} FROM accounts WHERE is_primary = 1", Self::ACCOUNT_COLUMNS);
        let primary = tx.query_row(&sql, [], Self::row_to_account)
            .map_err(|err| err.to_string())?;
        let token_key = if primary.uses_cookie_auth() { "oauth_token" } else { "api_key" };
        tx.execute(
            "DELETE FROM settings WHERE key IN ('api_key', 'oauth_token', 'user_name')",
            [],
        ).map_err(|err| err.to_string())?;
        for (key, value) in [
            ("server_url", primary.server_url.as_str()),
            (token_key, primary.token.as_str()),
            ("user_id", primary.user_id.as_str()),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, value],
            ).map_err(|err| err.to_string())?;
        }
        if let Some(name) = primary.user_name.as_deref() {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('user_name', ?1)",
                params![name],
            ).map_err(|err| err.to_string())?;
        }
        let account = tx.query_row(
            &format!("SELECT {} FROM accounts WHERE id = ?1", Self::ACCOUNT_COLUMNS),
            params![id],
            Self::row_to_account,
        ).map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(account)
    }

    pub fn list_accounts(&self) -> Result<Vec<Account>, String> {
        let conn = self.open()?;
        let sql = format!(
            "SELECT {} FROM accounts ORDER BY is_primary DESC, created_at ASC",
            Self::ACCOUNT_COLUMNS
        );
        let mut stmt = conn.prepare(&sql).map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], Self::row_to_account)
            .map_err(|err| err.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    pub fn get_account(&self, id: &str) -> Result<Option<Account>, String> {
        let conn = self.open()?;
        let sql = format!(
            "SELECT {} FROM accounts WHERE id = ?1",
            Self::ACCOUNT_COLUMNS
        );
        let mut stmt = conn.prepare(&sql).map_err(|err| err.to_string())?;
        stmt.query_row(params![id], Self::row_to_account)
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other.to_string()),
            })
    }

    pub fn find_account_by_user(
        &self,
        server_url: &str,
        user_id: &str,
    ) -> Result<Option<Account>, String> {
        let normalized_url = server_url.trim_end_matches('/');
        let conn = self.open()?;
        let sql = format!(
            "SELECT {} FROM accounts WHERE server_url = ?1 AND user_id = ?2",
            Self::ACCOUNT_COLUMNS
        );
        let mut stmt = conn.prepare(&sql).map_err(|err| err.to_string())?;
        stmt.query_row(params![normalized_url, user_id], Self::row_to_account)
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other.to_string()),
            })
    }

    pub fn get_primary_account(&self) -> Result<Option<Account>, String> {
        let conn = self.open()?;
        let sql = format!(
            "SELECT {} FROM accounts WHERE is_primary = 1 LIMIT 1",
            Self::ACCOUNT_COLUMNS
        );
        let mut stmt = conn.prepare(&sql).map_err(|err| err.to_string())?;
        stmt.query_row([], Self::row_to_account)
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other.to_string()),
            })
    }

    pub fn count_accounts(&self) -> Result<i64, String> {
        let conn = self.open()?;
        conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|err| err.to_string())
    }

    /// Mark `id` as the only primary account.
    pub fn set_primary_account(&self, id: &str) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let affected = tx
            .execute(
                "UPDATE accounts SET is_primary = 1, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
                params![id],
            )
            .map_err(|err| err.to_string())?;
        if affected == 0 {
            return Err(format!("account not found: {}", id));
        }
        tx.execute(
            "UPDATE accounts SET is_primary = 0, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id <> ?1",
            params![id],
        )
        .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        log::info!("[accounts] primary account set to id={}", id);
        Ok(())
    }

    /// Remove an account and all of its locally cached library data. If the
    /// removed account was primary, the oldest remaining account is promoted.
    /// Returns the id of the new primary account (if any remain).
    pub fn remove_account(&self, id: &str) -> Result<Option<String>, String> {
        let was_primary = self
            .get_account(id)?
            .map(|account| account.is_primary)
            .unwrap_or(false);

        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        // Drop all of this account's cached library rows, then the account row.
        for table in [
            "trashed_assets",
            "assets",
            "albums",
            "album_assets",
            "people",
            "asset_people",
            "pending_mutations",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE account_id = ?1"),
                params![id],
            )
            .map_err(|err| err.to_string())?;
        }
        tx.execute("DELETE FROM accounts WHERE id = ?1", params![id])
            .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;

        let mut new_primary = None;
        if was_primary {
            if let Some(next) = self.list_accounts()?.into_iter().next() {
                self.set_primary_account(&next.id)?;
                new_primary = Some(next.id);
            }
        }
        log::info!(
            "[accounts] removed account id={} was_primary={} new_primary={:?}",
            id,
            was_primary,
            new_primary
        );
        Ok(new_primary)
    }

    /// Remove every registered account (used on full sign-out).
    pub fn clear_all_accounts(&self) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute("DELETE FROM accounts", [])
            .map_err(|err| err.to_string())?;
        log::info!("[accounts] cleared all accounts");
        Ok(())
    }

    /// One-time migration: if no accounts are registered yet but legacy
    /// single-account credentials exist in `settings`, promote them to a
    /// primary account so existing users are not logged out on upgrade.
    pub fn migrate_legacy_account_if_needed(&self) -> Result<(), String> {
        if self.count_accounts()? > 0 {
            return Ok(());
        }
        let Some((server_url, token, is_oauth)) = self.get_auth_credentials()? else {
            return Ok(());
        };
        let Some((user_id, user_name)) = self.get_user_info()? else {
            return Ok(());
        };
        let auth_type = if is_oauth { "oauth" } else { "api_key" };
        self.upsert_account(
            &server_url,
            &user_id,
            user_name.as_deref(),
            None,
            auth_type,
            &token,
        )?;
        log::info!("[accounts] migrated legacy single-account credentials to primary account");
        Ok(())
    }

    /// Enqueue an asset mutation that could not be sent to the server (because
    /// it was offline) so it can be replayed once connectivity is restored.
    pub fn enqueue_mutation(
        &self,
        account_id: &str,
        asset_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "INSERT INTO pending_mutations (asset_id, account_id, kind, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![asset_id, account_id, kind, payload_json],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// List queued mutations in the order they were created (oldest first).
    pub fn list_pending_mutations(&self) -> Result<Vec<PendingMutation>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, asset_id, account_id, kind, payload_json, created_at
                 FROM pending_mutations ORDER BY id ASC",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PendingMutation {
                    id: row.get(0)?,
                    asset_id: row.get(1)?,
                    account_id: row.get(2)?,
                    kind: row.get(3)?,
                    payload_json: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })
            .map_err(|err| err.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    /// Remove a queued mutation after it has been successfully replayed.
    pub fn delete_pending_mutation(&self, id: i64) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute("DELETE FROM pending_mutations WHERE id = ?1", params![id])
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Count of queued mutations awaiting replay.
    pub fn count_pending_mutations(&self) -> Result<i64, String> {
        let conn = self.open()?;
        conn.query_row("SELECT COUNT(*) FROM pending_mutations", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|err| err.to_string())
    }

    pub fn upsert_local_saved_asset(
        &self,
        asset_id: &str,
        album_id: Option<&str>,
        local_path: &str,
        file_name: &str,
        source_kind: &str,
        last_known_mtime_ms: Option<i64>,
        last_known_size_bytes: Option<i64>,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "
            INSERT INTO local_saved_assets (
                asset_id, album_id, local_path, file_name, source_kind,
                last_known_mtime_ms, last_known_size_bytes, last_scanned_at, created_at, updated_at
            )
            VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
            )
            ON CONFLICT(asset_id, local_path) DO UPDATE SET
                album_id = excluded.album_id,
                file_name = excluded.file_name,
                source_kind = excluded.source_kind,
                last_known_mtime_ms = excluded.last_known_mtime_ms,
                last_known_size_bytes = excluded.last_known_size_bytes,
                last_scanned_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
            ",
            params![
                asset_id,
                album_id,
                local_path,
                file_name,
                source_kind,
                last_known_mtime_ms,
                last_known_size_bytes,
            ],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn list_local_saved_assets(&self) -> Result<Vec<LocalSavedAsset>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id, asset_id, album_id, local_path, file_name, source_kind,
                       last_known_mtime_ms, last_known_size_bytes, last_scanned_at,
                       created_at, updated_at
                FROM local_saved_assets
                ORDER BY id ASC
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map([], |row| {
                Ok(LocalSavedAsset {
                    id: row.get(0)?,
                    asset_id: row.get(1)?,
                    album_id: row.get(2)?,
                    local_path: row.get(3)?,
                    file_name: row.get(4)?,
                    source_kind: row.get(5)?,
                    last_known_mtime_ms: row.get(6)?,
                    last_known_size_bytes: row.get(7)?,
                    last_scanned_at: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                })
            })
            .map_err(|err| err.to_string())?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    pub fn list_local_saved_asset_paths_for_asset(
        &self,
        asset_id: &str,
    ) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("SELECT local_path FROM local_saved_assets WHERE asset_id = ?1")
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![asset_id], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    pub fn list_local_saved_asset_paths_for_album(
        &self,
        album_id: &str,
    ) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "SELECT local_path FROM local_saved_assets WHERE album_id = ?1 ORDER BY id ASC",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![album_id], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    pub fn delete_local_saved_assets_for_asset(&self, asset_id: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "DELETE FROM local_saved_assets WHERE asset_id = ?1",
            params![asset_id],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn delete_local_saved_asset_by_path(
        &self,
        asset_id: &str,
        local_path: &str,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "DELETE FROM local_saved_assets WHERE asset_id = ?1 AND local_path = ?2",
            params![asset_id, local_path],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn delete_local_saved_assets_for_album(&self, album_id: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "DELETE FROM local_saved_assets WHERE album_id = ?1",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn delete_unresolved_local_saved_asset_changes_for_album(
        &self,
        album_id: &str,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "
            DELETE FROM local_saved_asset_changes
            WHERE resolved_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM ism_local_deletion_requests r
                              WHERE r.change_id = local_saved_asset_changes.id)
              AND EXISTS (
                SELECT 1
                FROM local_saved_assets lsa
                WHERE lsa.album_id = ?1
                  AND lsa.asset_id = local_saved_asset_changes.asset_id
                  AND lsa.local_path = local_saved_asset_changes.local_path
              )
            ",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn upsert_unresolved_local_saved_asset_change(
        &self,
        asset_id: &str,
        local_path: &str,
        file_name: &str,
        change_kind: &str,
        details_json: &str,
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let updated = tx
            .execute(
                "
            UPDATE local_saved_asset_changes
            SET file_name = ?4, details_json = ?5
            WHERE asset_id = ?1
              AND local_path = ?2
              AND change_kind = ?3
              AND resolved_at IS NULL
            ",
                params![asset_id, local_path, change_kind, file_name, details_json],
            )
            .map_err(|err| err.to_string())?;
        if updated == 0 {
            tx.execute(
                "
                INSERT INTO local_saved_asset_changes (
                    asset_id, local_path, file_name, change_kind, details_json, detected_at, resolved_at
                )
                VALUES (
                    ?1, ?2, ?3, ?4, ?5, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL
                )
                ",
                params![asset_id, local_path, file_name, change_kind, details_json],
            )
            .map_err(|err| err.to_string())?;
        }
        tx.commit().map_err(|err| err.to_string())
    }

    pub fn resolve_unresolved_local_saved_asset_change(
        &self,
        asset_id: &str,
        local_path: &str,
        change_kind: &str,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "
            UPDATE local_saved_asset_changes
            SET resolved_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
            WHERE asset_id = ?1
              AND local_path = ?2
              AND change_kind = ?3
              AND resolved_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM ism_local_deletion_requests r
                              WHERE r.change_id = local_saved_asset_changes.id)
            ",
            params![asset_id, local_path, change_kind],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn list_unresolved_local_saved_asset_changes(
        &self,
    ) -> Result<Vec<LocalSavedAssetChange>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id, asset_id, local_path, file_name, change_kind, details_json, detected_at, resolved_at
                FROM local_saved_asset_changes
                WHERE resolved_at IS NULL
                ORDER BY detected_at DESC, id DESC
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map([], |row| {
                Ok(LocalSavedAssetChange {
                    id: row.get(0)?,
                    asset_id: row.get(1)?,
                    local_path: row.get(2)?,
                    file_name: row.get(3)?,
                    change_kind: row.get(4)?,
                    details_json: row.get(5)?,
                    detected_at: row.get(6)?,
                    resolved_at: row.get(7)?,
                })
            })
            .map_err(|err| err.to_string())?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())
    }

    pub fn get_local_saved_asset_change_by_id(
        &self,
        change_id: i64,
    ) -> Result<Option<LocalSavedAssetChange>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id, asset_id, local_path, file_name, change_kind, details_json, detected_at, resolved_at
                FROM local_saved_asset_changes
                WHERE id = ?1
                ",
            )
            .map_err(|err| err.to_string())?;

        let row = stmt.query_row(params![change_id], |row| {
            Ok(LocalSavedAssetChange {
                id: row.get(0)?,
                asset_id: row.get(1)?,
                local_path: row.get(2)?,
                file_name: row.get(3)?,
                change_kind: row.get(4)?,
                details_json: row.get(5)?,
                detected_at: row.get(6)?,
                resolved_at: row.get(7)?,
            })
        });

        match row {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    pub fn resolve_local_saved_asset_changes_by_ids(&self, ids: &[i64]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }

        let conn = self.open()?;
        let placeholders = (1..=ids.len())
            .map(|index| format!("?{}", index))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "
            UPDATE local_saved_asset_changes
            SET resolved_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
            WHERE id IN ({}) AND resolved_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM ism_local_deletion_requests r
                              WHERE r.change_id = local_saved_asset_changes.id)
            ",
            placeholders
        );
        conn.execute(&sql, params_from_iter(ids.iter()))
            .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn dismiss_local_saved_deletion(&self, change_id: i64) -> Result<bool, String> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| err.to_string())?;
        let pending: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ism_local_deletion_requests WHERE change_id = ?1)",
                [change_id],
                |row| row.get(0),
            )
            .map_err(|err| err.to_string())?;
        if pending {
            return Err("Cannot skip this change: an ISM deletion may already be running. Its outcome must be verified before the notice can be cleared.".into());
        }
        tx.execute(
            "DELETE FROM local_saved_assets
             WHERE EXISTS (
               SELECT 1 FROM local_saved_asset_changes c
               WHERE c.id = ?1 AND c.resolved_at IS NULL AND c.change_kind = 'deleted'
                 AND c.asset_id = local_saved_assets.asset_id
                 AND c.local_path = local_saved_assets.local_path
             )",
            [change_id],
        )
        .map_err(|err| err.to_string())?;
        let resolved = tx
            .execute(
                "UPDATE local_saved_asset_changes
                 SET resolved_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE id = ?1 AND resolved_at IS NULL AND change_kind = 'deleted'",
                [change_id],
            )
            .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(resolved > 0)
    }

    pub fn update_local_saved_asset_snapshot(
        &self,
        asset_id: &str,
        local_path: &str,
        last_known_mtime_ms: Option<i64>,
        last_known_size_bytes: Option<i64>,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "
            UPDATE local_saved_assets
            SET last_known_mtime_ms = ?1,
                last_known_size_bytes = ?2,
                last_scanned_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
            WHERE asset_id = ?3 AND local_path = ?4
            ",
            params![
                last_known_mtime_ms,
                last_known_size_bytes,
                asset_id,
                local_path,
            ],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub(crate) fn open(&self) -> Result<Connection, String> {
        let mut conn = Connection::open(&self.db_path).map_err(|err| err.to_string())?;
        super::db_profile::install(&mut conn);
        Ok(conn)
    }

    pub fn upsert_assets(&self, account_id: &str, assets: &[AssetSummary]) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;

        for asset in assets {
            tx.execute(
                "
                INSERT INTO assets (
                    id, account_id, original_file_name, original_path, file_created_at, checksum, updated_at,
                    asset_type, duration, is_favorite, is_archived, visibility, rating, width, height, thumbhash, live_photo_video_id, owner_id
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, strftime('%s', 'now'), ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                ON CONFLICT(id) DO UPDATE SET
                    account_id = excluded.account_id,
                    original_file_name = excluded.original_file_name,
                    original_path = excluded.original_path,
                    file_created_at = excluded.file_created_at,
                    checksum = excluded.checksum,
                    updated_at = excluded.updated_at,
                    asset_type = excluded.asset_type,
                    duration = excluded.duration,
                    is_favorite = excluded.is_favorite,
                    is_archived = CASE WHEN EXISTS(SELECT 1 FROM pending_mutations p WHERE p.asset_id=assets.id AND p.account_id=assets.account_id AND p.kind IN ('delete_asset','restore_deleted','delete_version','visibility')) THEN assets.is_archived ELSE excluded.is_archived END,
                    visibility = CASE WHEN EXISTS(SELECT 1 FROM pending_mutations p WHERE p.asset_id=assets.id AND p.account_id=assets.account_id AND p.kind IN ('delete_asset','restore_deleted','delete_version','visibility')) THEN assets.visibility ELSE excluded.visibility END,
                    rating = excluded.rating,
                    width = excluded.width,
                    height = excluded.height,
                    thumbhash = excluded.thumbhash,
                    live_photo_video_id = excluded.live_photo_video_id,
                    owner_id = CASE WHEN EXISTS(
                        SELECT 1 FROM accounts old JOIN accounts new
                        ON old.id=assets.account_id AND new.id=excluded.account_id
                        WHERE rtrim(old.server_url,'/')<>rtrim(new.server_url,'/')
                    ) THEN excluded.owner_id ELSE COALESCE(excluded.owner_id, assets.owner_id) END
                ",
                params![
                    asset.id,
                    account_id,
                    asset.original_file_name,
                    asset.original_path,
                    asset.file_created_at,
                    asset.checksum,
                    asset.r#type,
                    asset.duration,
                    asset.is_favorite as i32,
                    asset.is_archived as i32,
                    asset.visibility,
                    asset.rating,
                    asset.width,
                    asset.height,
                    asset.thumbhash,
                    asset.live_photo_video_id,
                    asset.owner_id.as_deref().filter(|id| !id.trim().is_empty())
                ],
            )
            .map_err(|err| err.to_string())?;
        }

        tx.commit().map_err(|err| err.to_string())
    }

    /// Count how many of the given asset ids are NOT yet present in the local
    /// cache. Used by quick sync to detect when a newest-first page has reached
    /// already-known assets so it can stop paging early instead of re-scanning
    /// the entire library.
    pub fn count_new_asset_ids(&self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }

        let conn = self.open()?;
        let mut existing = 0usize;

        for id in ids {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM assets WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .map_err(|err| err.to_string())?;

            if count > 0 {
                existing += 1;
            }
        }

        Ok(ids.len() - existing)
    }

    /// Return the subset of the given asset ids that already exist in the local
    /// cache. Quick sync uses this to skip the expensive per-asset metadata
    /// fetch + re-write for already-cached assets that fall outside the recent
    /// overlap window, so pressing "Check for New Photos" returns quickly when
    /// there is nothing new.
    pub fn get_existing_asset_ids(&self, ids: &[String]) -> Result<HashSet<String>, String> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }

        let conn = self.open()?;
        let mut existing = HashSet::with_capacity(ids.len());

        for id in ids {
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM assets WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .map_err(|err| err.to_string())?;

            if found > 0 {
                existing.insert(id.clone());
            }
        }

        Ok(existing)
    }

    pub fn get_asset_ids_in_created_at_window(
        &self,
        account_id: &str,
        window_start: &str,
        window_end: &str,
    ) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id
                FROM assets
                WHERE account_id = ?1
                  AND file_created_at IS NOT NULL
                  AND COALESCE(is_archived,0)=0 AND COALESCE(visibility,'timeline')<>'archive'
                  AND id NOT IN (SELECT asset_id FROM trashed_assets WHERE account_id = ?1)
                  AND id NOT IN (SELECT asset_id FROM pending_mutations WHERE account_id = ?1)
                  AND julianday(file_created_at) >= julianday(?2)
                  AND julianday(file_created_at) <= julianday(?3)
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map(params![account_id, window_start, window_end], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|err| err.to_string())?;

        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|err| err.to_string())?);
        }

        Ok(ids)
    }

    pub fn delete_assets_and_links_by_ids(&self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }

        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let placeholders = (1..=ids.len())
            .map(|index| format!("?{}", index))
            .collect::<Vec<_>>()
            .join(",");

        let delete_asset_people_sql = format!(
            "DELETE FROM asset_people WHERE asset_id IN ({})",
            placeholders
        );
        tx.execute(&delete_asset_people_sql, params_from_iter(ids.iter()))
            .map_err(|err| err.to_string())?;

        let delete_album_assets_sql = format!(
            "DELETE FROM album_assets WHERE asset_id IN ({})",
            placeholders
        );
        tx.execute(&delete_album_assets_sql, params_from_iter(ids.iter()))
            .map_err(|err| err.to_string())?;

        let delete_pending_mutations_sql = format!(
            "DELETE FROM pending_mutations WHERE asset_id IN ({})",
            placeholders
        );
        tx.execute(&delete_pending_mutations_sql, params_from_iter(ids.iter()))
            .map_err(|err| err.to_string())?;

        let delete_assets_sql = format!("DELETE FROM assets WHERE id IN ({})", placeholders);
        let deleted = tx
            .execute(&delete_assets_sql, params_from_iter(ids.iter()))
            .map_err(|err| err.to_string())?;
        tx.execute(
            &format!("DELETE FROM trashed_assets WHERE asset_id IN ({})", placeholders),
            params_from_iter(ids.iter()),
        ).map_err(|err| err.to_string())?;

        tx.commit().map_err(|err| err.to_string())?;
        Ok(deleted)
    }

    pub fn upsert_assets_with_metadata(
        &self,
        account_id: &str,
        assets: &[AssetSummaryExtended],
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;

        for asset in assets {
            tx.execute(
                "
                INSERT INTO assets (
                    id, account_id, original_file_name, description, original_path, file_created_at, checksum, updated_at,
                    asset_type, duration, is_favorite, is_archived, visibility, rating,
                    width, height, thumbhash, camera, lens, file_size_bytes, file_extension, people, tags, exif_info_json, live_photo_video_id, owner_id
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, strftime('%s', 'now'), ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)
                ON CONFLICT(id) DO UPDATE SET
                    account_id = excluded.account_id,
                    original_file_name = excluded.original_file_name,
                    description = excluded.description,
                    original_path = excluded.original_path,
                    file_created_at = excluded.file_created_at,
                    checksum = excluded.checksum,
                    updated_at = excluded.updated_at,
                    asset_type = excluded.asset_type,
                    duration = excluded.duration,
                    is_favorite = excluded.is_favorite,
                    is_archived = CASE WHEN EXISTS(SELECT 1 FROM pending_mutations p WHERE p.asset_id=assets.id AND p.account_id=assets.account_id AND p.kind IN ('delete_asset','restore_deleted','delete_version','visibility')) THEN assets.is_archived ELSE excluded.is_archived END,
                    visibility = CASE WHEN EXISTS(SELECT 1 FROM pending_mutations p WHERE p.asset_id=assets.id AND p.account_id=assets.account_id AND p.kind IN ('delete_asset','restore_deleted','delete_version','visibility')) THEN assets.visibility ELSE excluded.visibility END,
                    rating = excluded.rating,
                    width = excluded.width,
                    height = excluded.height,
                    thumbhash = excluded.thumbhash,
                    camera = excluded.camera,
                    lens = excluded.lens,
                    file_size_bytes = excluded.file_size_bytes,
                    file_extension = excluded.file_extension,
                    people = excluded.people,
                    tags = excluded.tags,
                    exif_info_json = excluded.exif_info_json,
                    live_photo_video_id = excluded.live_photo_video_id,
                    owner_id = CASE WHEN EXISTS(
                        SELECT 1 FROM accounts old JOIN accounts new
                        ON old.id=assets.account_id AND new.id=excluded.account_id
                        WHERE rtrim(old.server_url,'/')<>rtrim(new.server_url,'/')
                    ) THEN excluded.owner_id ELSE COALESCE(excluded.owner_id, assets.owner_id) END
                ",
                params![
                    asset.id,
                    account_id,
                    asset.original_file_name,
                    asset.description,
                    asset.original_path,
                    asset.file_created_at,
                    asset.checksum,
                    asset.r#type,
                    asset.duration,
                    asset.is_favorite as i32,
                    asset.is_archived as i32,
                    asset.visibility,
                    asset.rating,
                    asset.width,
                    asset.height,
                    asset.thumbhash,
                    asset.camera,
                    asset.lens,
                    asset.file_size_bytes,
                    asset.file_extension,
                    asset.people,
                    asset.tags,
                    asset.exif_info_json,
                    asset.live_photo_video_id,
                    asset.owner_id.as_deref().filter(|id| !id.trim().is_empty())
                ],
            )
            .map_err(|err| err.to_string())?;
        }

        tx.commit().map_err(|err| err.to_string())?;
        for asset in assets {
            if let Some(stack) = &asset.stack {
                self.sync_asset_stack(account_id, stack)?;
            }
        }
        Ok(())
    }

    pub fn update_asset_description(
        &self,
        asset_id: &str,
        description: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET description = ?2, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![asset_id, description],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn update_asset_favorite(&self, asset_id: &str, is_favorite: bool) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET is_favorite = ?2, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![asset_id, is_favorite],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn update_asset_visibility(&self, asset_id: &str, visibility: &str) -> Result<(), String> {
        let is_archived = visibility.eq_ignore_ascii_case("archive");
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET visibility = ?2, is_archived = ?3, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![asset_id, visibility, is_archived],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn update_asset_rating(&self, asset_id: &str, rating: Option<i32>) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET rating = ?2, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![asset_id, rating],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn mark_asset_local_versions(
        &self,
        asset_id: &str,
        thumbnail_local: bool,
        preview_local: bool,
        full_resolution_local: bool,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET thumbnail_local = ?2, preview_local = ?3, full_resolution_local = ?4, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![
                asset_id,
                if thumbnail_local { 1 } else { 0 },
                if preview_local { 1 } else { 0 },
                if full_resolution_local { 1 } else { 0 },
            ],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    /// Updates only the `full_resolution_local` download flag for an asset,
    /// leaving the thumbnail/preview cache flags untouched. Used when a locally
    /// saved original is detected as removed from disk so the badge no longer
    /// reports the asset as downloaded.
    pub fn set_asset_full_resolution_local(
        &self,
        asset_id: &str,
        full_resolution_local: bool,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE assets SET full_resolution_local = ?2, updated_at = strftime('%s', 'now') WHERE id = ?1",
            params![asset_id, if full_resolution_local { 1 } else { 0 }],
        )
        .map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn get_assets(
        &self,
        page: u32,
        page_size: u32,
        search: Option<&str>,
        filter: Option<&str>,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<(Vec<AssetSummary>, bool), String> {
        let conn = self.open()?;
        let offset = i64::from(page) * i64::from(page_size);

        let limit = i64::from(page_size) + 1;
        // The search box uses the structured metadata query syntax, applied
        // through criteria so paged queries and full layouts stay aligned.
        let merged_criteria = criteria_with_search(search, criteria);
        let criteria = merged_criteria.as_ref().or(criteria);
        let search_pattern: Option<String> = None;
        let filter_clause = asset_filter_where_clause(filter);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();

        let mut items = if let Some(pattern) = search_pattern.as_deref() {
            // Criteria placeholders start after ?1=limit, ?2=offset, ?3=pattern.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 4, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE
                        (
                            original_file_name LIKE ?3 COLLATE NOCASE
                            OR COALESCE(camera, '') LIKE ?3 COLLATE NOCASE
                            OR COALESCE(lens, '') LIKE ?3 COLLATE NOCASE
                            OR COALESCE(file_extension, '') LIKE ?3 COLLATE NOCASE
                            OR COALESCE(people, '') LIKE ?3 COLLATE NOCASE
                            OR COALESCE(tags, '') LIKE ?3 COLLATE NOCASE
                        )
                        AND ({}){}
                    ORDER BY {}
                    LIMIT ?1 OFFSET ?2
                    ",
                filter_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![
                Box::new(limit),
                Box::new(offset),
                Box::new(pattern.to_string()),
            ];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;

            let mut branch_items = Vec::new();
            for row in rows {
                branch_items.push(row.map_err(|err| err.to_string())?);
            }

            branch_items
        } else {
            // Criteria placeholders start after ?1=limit, ?2=offset.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 3, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE ({}){}
                    ORDER BY {}
                    LIMIT ?1 OFFSET ?2
                    ",
                filter_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![Box::new(limit), Box::new(offset)];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;

            let mut branch_items = Vec::new();
            for row in rows {
                branch_items.push(row.map_err(|err| err.to_string())?);
            }

            branch_items
        };

        let has_next_page = items.len() > page_size as usize;
        if has_next_page {
            items.truncate(page_size as usize);
        }
        self.populate_cached_asset_metadata(&mut items)?;

        Ok((items, has_next_page))
    }

    pub fn get_all_assets(
        &self,
        search: Option<&str>,
        filter: Option<&str>,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<Vec<AssetSummary>, String> {
        let conn = self.open()?;
        // The search box uses the structured metadata query syntax, applied
        // through criteria so paged queries and full layouts stay aligned.
        let merged_criteria = criteria_with_search(search, criteria);
        let criteria = merged_criteria.as_ref().or(criteria);
        let search_pattern: Option<String> = None;
        let filter_clause = asset_filter_where_clause(filter);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();

        let items = if let Some(pattern) = search_pattern.as_deref() {
            // Criteria placeholders start after ?1=pattern.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 2, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE
                        (
                            original_file_name LIKE ?1 COLLATE NOCASE
                            OR COALESCE(camera, '') LIKE ?1 COLLATE NOCASE
                            OR COALESCE(lens, '') LIKE ?1 COLLATE NOCASE
                            OR COALESCE(file_extension, '') LIKE ?1 COLLATE NOCASE
                            OR COALESCE(people, '') LIKE ?1 COLLATE NOCASE
                            OR COALESCE(tags, '') LIKE ?1 COLLATE NOCASE
                        )
                        AND ({}){}
                    ORDER BY {}
                    ",
                filter_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![Box::new(pattern.to_string())];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;

            let mut branch_items = Vec::new();
            for row in rows {
                branch_items.push(row.map_err(|err| err.to_string())?);
            }

            branch_items
        } else {
            // No positional params; criteria placeholders start at ?1.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 1, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE ({}){}
                    ORDER BY {}
                    ",
                filter_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let rows = stmt
                .query_map(params_from_iter(criteria_params.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;

            let mut branch_items = Vec::new();
            for row in rows {
                branch_items.push(row.map_err(|err| err.to_string())?);
            }

            branch_items
        };

        let mut items = items;
        self.populate_cached_asset_metadata(&mut items)?;
        Ok(items)
    }

    pub fn get_asset_days(
        &self,
        search: Option<&str>,
        filter: Option<&str>,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        // The search box uses the structured metadata query syntax, applied
        // through criteria so paged queries and full layouts stay aligned.
        let merged_criteria = criteria_with_search(search, criteria);
        let criteria = merged_criteria.as_ref().or(criteria);
        let search_pattern: Option<String> = None;
        let filter_clause = asset_filter_where_clause(filter);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let day_order = sort.day_key_order();

        let days = if let Some(pattern) = search_pattern.as_deref() {
            // Criteria placeholders start after ?1=pattern.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 2, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                                "
                                        SELECT DISTINCT substr(file_created_at, 1, 10) AS day_key
                                        FROM assets
                                        WHERE file_created_at IS NOT NULL
                                            AND length(file_created_at) >= 10
                                            AND (
                                                original_file_name LIKE ?1 COLLATE NOCASE
                                                OR COALESCE(camera, '') LIKE ?1 COLLATE NOCASE
                                                OR COALESCE(lens, '') LIKE ?1 COLLATE NOCASE
                                                OR COALESCE(file_extension, '') LIKE ?1 COLLATE NOCASE
                                                OR COALESCE(people, '') LIKE ?1 COLLATE NOCASE
                                                OR COALESCE(tags, '') LIKE ?1 COLLATE NOCASE
                                            )
                                            AND ({}){}
                                        ORDER BY day_key {}
                                        ",
                                filter_clause, criteria_sql, day_order
                        );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![Box::new(pattern.to_string())];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), |row| row.get::<_, String>(0))
                .map_err(|err| err.to_string())?;

            let mut branch_days = Vec::new();
            for row in rows {
                branch_days.push(row.map_err(|err| err.to_string())?);
            }

            branch_days
        } else {
            // No positional params; criteria placeholders start at ?1.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 1, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                    SELECT DISTINCT substr(file_created_at, 1, 10) AS day_key
                    FROM assets
                    WHERE file_created_at IS NOT NULL
                      AND length(file_created_at) >= 10
                      AND ({}){}
                    ORDER BY day_key {}
                    ",
                filter_clause, criteria_sql, day_order
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let rows = stmt
                .query_map(params_from_iter(criteria_params.iter()), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|err| err.to_string())?;

            let mut branch_days = Vec::new();
            for row in rows {
                branch_days.push(row.map_err(|err| err.to_string())?);
            }

            branch_days
        };

        Ok(days)
    }

    pub fn get_asset_details(
        &self,
        asset_id: &str,
    ) -> Result<Option<AssetSummaryExtended>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT
                    id,
                    original_file_name,
                    description,
                    original_path,
                    file_created_at,
                    checksum,
                    asset_type,
                    duration,
                    is_favorite,
                    is_archived,
                    visibility,
                    rating,
                    width,
                    height,
                    thumbhash,
                    camera,
                    lens,
                    file_size_bytes,
                    file_extension,
                    people,
                    tags,
                    exif_info_json,
                    account_id,
                    thumbnail_local,
                    preview_local,
                    full_resolution_local,
                    (SELECT COALESCE(NULLIF(user_name, ''), user_email, user_id)
                       FROM accounts WHERE accounts.id = assets.account_id) AS account_name,
                    live_photo_video_id,
                    owner_id
                FROM assets
                WHERE id = ?1
                LIMIT 1
                ",
            )
            .map_err(|err| err.to_string())?;

        let mut rows = stmt
            .query_map(params![asset_id], map_asset_summary_extended)
            .map_err(|err| err.to_string())?;

        match rows.next() {
            Some(result) => {
                let mut asset = result.map_err(|err| err.to_string())?;
                let rules = load_my_photos_rules(&conn);
                let day = normalized_asset_day(asset.file_created_at.as_deref());
                let camera = asset.camera.as_deref().map(str::trim).unwrap_or("");
                let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                asset.is_my_photo = match day {
                    Some(day) if !camera.is_empty() => rules
                        .iter()
                        .any(|rule| rule_matches_asset(rule, camera, &day, &today)),
                    _ => false,
                };
                Ok(Some(asset))
            }
            None => Ok(None),
        }
    }

    /// Read a single cached asset as an [`AssetSummary`], used to build optimistic
    /// responses for mutations applied locally while offline.
    pub fn get_asset_summary(&self, asset_id: &str) -> Result<Option<AssetSummary>, String> {
        let details = self.get_asset_details(asset_id)?;
        let mut summary = details.map(|asset| AssetSummary {
            id: asset.id,
            owner_id: asset.owner_id,
            stack_count: None,
            stack_original_id: None,
            is_stack_secondary: false,
            original_file_name: asset.original_file_name,
            original_path: asset.original_path,
            file_created_at: asset.file_created_at,
            checksum: asset.checksum,
            r#type: asset.r#type,
            duration: asset.duration,
            live_photo_video_id: asset.live_photo_video_id,
            is_favorite: asset.is_favorite,
            is_archived: asset.is_archived,
            is_trashed: false,
            visibility: asset.visibility,
            rating: asset.rating,
            width: asset.width,
            height: asset.height,
            thumbhash: asset.thumbhash,
        });
        if let Some(asset) = summary.as_mut() {
            self.populate_cached_asset_metadata(std::slice::from_mut(asset))?;
        }
        Ok(summary)
    }

    fn populate_cached_asset_metadata(&self, assets: &mut [AssetSummary]) -> Result<(), String> {
        if assets.is_empty() {
            return Ok(());
        }
        self.init_media()?;
        let conn = self.open()?;
        for asset in assets {
            (asset.live_photo_video_id, asset.owner_id) = conn
                .query_row(
                    "SELECT live_photo_video_id, owner_id FROM assets WHERE id=?1",
                    [&asset.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|error| format!("[live-photo:cache] {}: {error}", asset.id))?;
            asset.is_trashed = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM trashed_assets t JOIN assets owner
                 ON owner.id=t.asset_id AND owner.account_id=t.account_id WHERE owner.id=?1)",
                [&asset.id], |row| row.get(0),
            ).map_err(|e| e.to_string())?;
            let (root_id, count, secondary): (Option<String>, Option<u32>, i32) = conn
                .query_row(
                    "SELECT
                        COALESCE((SELECT original_asset_id FROM edit_versions WHERE asset_id=?1), ?1),
                        CASE WHEN EXISTS(SELECT 1 FROM edit_versions WHERE asset_id=?1 OR original_asset_id=?1)
                            THEN (SELECT COUNT(*) + 1 FROM edit_versions ev JOIN assets a ON a.id=ev.asset_id WHERE ev.original_asset_id=
                                COALESCE((SELECT original_asset_id FROM edit_versions WHERE asset_id=?1), ?1)
                                AND COALESCE(a.is_archived,0)=0 AND COALESCE(a.visibility,'timeline')<>'archive'
                                AND NOT EXISTS(SELECT 1 FROM trashed_assets t WHERE t.asset_id=a.id AND t.account_id=a.account_id))
                            ELSE NULL END,
                        COALESCE((SELECT is_stack_secondary FROM assets WHERE id=?1), 0)",
                    [&asset.id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|error| error.to_string())?;
            asset.stack_original_id = count.map(|_| root_id).flatten();
            asset.stack_count = count;
            asset.is_stack_secondary = secondary != 0;
        }
        Ok(())
    }

    pub fn get_asset_jump_target_page(
        &self,
        date_key: &str,
        page_size: u32,
        search: Option<&str>,
        filter: Option<&str>,
        criteria: Option<&AssetFilterCriteria>,
    ) -> Result<Option<u32>, String> {
        let conn = self.open()?;
        // The search box uses the structured metadata query syntax, applied
        // through criteria so paged queries and full layouts stay aligned.
        let merged_criteria = criteria_with_search(search, criteria);
        let criteria = merged_criteria.as_ref().or(criteria);
        let search_pattern: Option<String> = None;
        let filter_clause = asset_filter_where_clause(filter);

        let exists = if let Some(pattern) = search_pattern.as_deref() {
            // Criteria placeholders start after ?1=date_key, ?2=pattern.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 3, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                SELECT EXISTS(
                    SELECT 1
                    FROM assets
                    WHERE file_created_at IS NOT NULL
                      AND substr(file_created_at, 1, 10) = ?1
                      AND (
                        original_file_name LIKE ?2 COLLATE NOCASE
                        OR COALESCE(camera, '') LIKE ?2 COLLATE NOCASE
                        OR COALESCE(lens, '') LIKE ?2 COLLATE NOCASE
                        OR COALESCE(file_extension, '') LIKE ?2 COLLATE NOCASE
                        OR COALESCE(people, '') LIKE ?2 COLLATE NOCASE
                        OR COALESCE(tags, '') LIKE ?2 COLLATE NOCASE
                      )
                      AND ({}){}
                )
                ",
                filter_clause, criteria_sql
            );
            let mut bind: DynParams = vec![
                Box::new(date_key.to_string()),
                Box::new(pattern.to_string()),
            ];
            bind.extend(criteria_params);
            conn.query_row(&query, params_from_iter(bind.iter()), |row| {
                row.get::<_, i32>(0)
            })
        } else {
            // Criteria placeholders start after ?1=date_key.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 2, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                SELECT EXISTS(
                    SELECT 1
                    FROM assets
                    WHERE file_created_at IS NOT NULL
                      AND substr(file_created_at, 1, 10) = ?1
                      AND ({}){}
                )
                ",
                filter_clause, criteria_sql
            );
            let mut bind: DynParams = vec![Box::new(date_key.to_string())];
            bind.extend(criteria_params);
            conn.query_row(&query, params_from_iter(bind.iter()), |row| {
                row.get::<_, i32>(0)
            })
        }
        .map_err(|err| err.to_string())?;

        if exists == 0 {
            return Ok(None);
        }

        let newer_count = if let Some(pattern) = search_pattern.as_deref() {
            // Criteria placeholders start after ?1=date_key, ?2=pattern.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 3, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                                SELECT COUNT(*)
                                FROM assets
                                WHERE file_created_at IS NOT NULL
                                    AND substr(file_created_at, 1, 10) > ?1
                                    AND (
                                        original_file_name LIKE ?2 COLLATE NOCASE
                                        OR COALESCE(camera, '') LIKE ?2 COLLATE NOCASE
                                        OR COALESCE(lens, '') LIKE ?2 COLLATE NOCASE
                                        OR COALESCE(file_extension, '') LIKE ?2 COLLATE NOCASE
                                        OR COALESCE(people, '') LIKE ?2 COLLATE NOCASE
                                        OR COALESCE(tags, '') LIKE ?2 COLLATE NOCASE
                                    )
                                    AND ({}){}
                                ",
                filter_clause, criteria_sql
            );
            let mut bind: DynParams = vec![
                Box::new(date_key.to_string()),
                Box::new(pattern.to_string()),
            ];
            bind.extend(criteria_params);
            conn.query_row(&query, params_from_iter(bind.iter()), |row| {
                row.get::<_, i64>(0)
            })
        } else {
            // Criteria placeholders start after ?1=date_key.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 2, matches!(filter, Some("archived" | "trashed")));
            let query = format!(
                "
                                SELECT COUNT(*)
                                FROM assets
                                WHERE file_created_at IS NOT NULL
                                    AND substr(file_created_at, 1, 10) > ?1
                                    AND ({}){}
                                ",
                filter_clause, criteria_sql
            );
            let mut bind: DynParams = vec![Box::new(date_key.to_string())];
            bind.extend(criteria_params);
            conn.query_row(&query, params_from_iter(bind.iter()), |row| {
                row.get::<_, i64>(0)
            })
        }
        .map_err(|err| err.to_string())?;

        Ok(Some((newer_count as u32) / page_size))
    }

    pub fn upsert_albums(
        &self,
        account_id: &str,
        albums: &[crate::services::immich_client::AlbumSummary],
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        Self::upsert_album_rows(&tx, account_id, albums)?;
        tx.commit().map_err(|err| err.to_string())
    }

    /// Replace an account's complete, successfully fetched album list: upsert
    /// every returned album and drop that account's cached albums the server no
    /// longer returns (deleted, or no longer shared with the account). Returns
    /// the ids of the removed albums.
    pub fn replace_albums(
        &self,
        account_id: &str,
        albums: &[crate::services::immich_client::AlbumSummary],
    ) -> Result<Vec<String>, String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        Self::upsert_album_rows(&tx, account_id, albums)?;

        let current: HashSet<&str> = albums.iter().map(|album| album.id.as_str()).collect();
        let stale: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT id FROM albums WHERE account_id = ?1")
                .map_err(|err| err.to_string())?;
            let ids = stmt
                .query_map(params![account_id], |row| row.get::<_, String>(0))
                .map_err(|err| err.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| err.to_string())?;
            ids.into_iter()
                .filter(|id| !current.contains(id.as_str()))
                .collect()
        };
        for album_id in &stale {
            Self::delete_album_rows(&tx, album_id)?;
        }

        tx.commit().map_err(|err| err.to_string())?;
        log::info!(
            "[albums.cache] snapshot replaced account={} count={} removed={} removed_ids={:?}",
            account_id,
            albums.len(),
            stale.len(),
            stale
        );
        Ok(stale)
    }

    fn upsert_album_rows(
        conn: &Connection,
        account_id: &str,
        albums: &[crate::services::immich_client::AlbumSummary],
    ) -> Result<(), String> {
        for album in albums {
            conn.execute(
                "
                INSERT INTO albums (
                    id, account_id, album_name, album_thumbnail_asset_id, owner_id, shared,
                    created_at, updated_at, start_date, end_date, asset_count,
                    owner_name, owner_email, description, saved_local_folder_path
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                        (SELECT saved_local_folder_path FROM albums WHERE id = ?1))
                ON CONFLICT(id) DO UPDATE SET
                    account_id = excluded.account_id,
                    album_name = excluded.album_name,
                    album_thumbnail_asset_id = excluded.album_thumbnail_asset_id,
                    owner_id = excluded.owner_id,
                    shared = excluded.shared,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    start_date = excluded.start_date,
                    end_date = excluded.end_date,
                    asset_count = excluded.asset_count,
                    owner_name = excluded.owner_name,
                    owner_email = excluded.owner_email,
                    description = excluded.description,
                    saved_local_folder_path = COALESCE(albums.saved_local_folder_path, excluded.saved_local_folder_path)
                ",
                params![
                    album.id,
                    account_id,
                    album.album_name,
                    album.album_thumbnail_asset_id,
                    album.owner_id,
                    album.shared as i32,
                    album.created_at,
                    album.updated_at,
                    album.start_date,
                    album.end_date,
                    album.asset_count,
                    album.owner.as_ref().and_then(|owner| owner.name.clone()),
                    album.owner.as_ref().and_then(|owner| owner.email.clone()),
                    album.description,
                ],
            )
            .map_err(|err| err.to_string())?;
        }

        Ok(())
    }

    pub fn get_albums(&self) -> Result<Vec<CachedAlbumSummary>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id, album_name, album_thumbnail_asset_id, owner_id, shared,
                       created_at, updated_at, start_date, end_date, asset_count,
                      owner_name, owner_email, description, saved_local_folder_path, account_id
                FROM albums
                ORDER BY COALESCE(start_date, created_at, updated_at) DESC
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map([], |row| {
                Ok(CachedAlbumSummary {
                    id: row.get(0)?,
                    album_name: row.get(1)?,
                    album_thumbnail_asset_id: row.get(2)?,
                    owner_id: row.get(3)?,
                    shared: row.get::<_, Option<i32>>(4)?.unwrap_or(0) != 0,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    start_date: row.get(7)?,
                    end_date: row.get(8)?,
                    asset_count: row.get(9)?,
                    owner_name: row.get(10)?,
                    owner_email: row.get(11)?,
                    description: row.get(12)?,
                    saved_local_folder_path: row.get(13)?,
                    account_id: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
                })
            })
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|err| err.to_string())?);
        }

        Ok(items)
    }

    pub fn update_album_saved_local_folder_path(
        &self,
        album_id: &str,
        folder_path: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE albums SET saved_local_folder_path = ?2 WHERE id = ?1",
            params![album_id, folder_path],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Updates the cached name after the server confirmed a rename. Only the
    /// name changes, so cached counts, cover and sharing stay untouched.
    pub fn rename_cached_album(&self, album_id: &str, album_name: &str) -> Result<(), String> {
        let conn = self.open()?;
        let updated = conn
            .execute(
                "UPDATE albums SET album_name = ?2 WHERE id = ?1",
                params![album_id, album_name],
            )
            .map_err(|err| err.to_string())?;
        if updated == 0 {
            return Err(format!("album not found in local cache: {album_id}"));
        }
        Ok(())
    }

    /// Drops a server-deleted album from the local cache. Cached assets and
    /// locally saved files are kept (the photos still exist in the library);
    /// saved copies are only detached from the removed album.
    pub fn delete_cached_album(&self, album_id: &str) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        Self::delete_album_rows(&tx, album_id)?;
        tx.commit().map_err(|err| err.to_string())
    }

    fn delete_album_rows(conn: &Connection, album_id: &str) -> Result<(), String> {
        conn.execute(
            "DELETE FROM album_assets WHERE album_id = ?1",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "DELETE FROM recent_albums WHERE album_id = ?1",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "UPDATE local_saved_assets SET album_id = NULL WHERE album_id = ?1",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;
        conn.execute("DELETE FROM albums WHERE id = ?1", params![album_id])
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn has_album(&self, album_id: &str) -> Result<bool, String> {
        let conn = self.open()?;
        let exists = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM albums WHERE id = ?1)",
                params![album_id],
                |row| row.get::<_, i32>(0),
            )
            .map_err(|err| err.to_string())?;

        Ok(exists != 0)
    }

    /// Resolve which account a cached asset belongs to, for routing per-asset
    /// network operations to the correct server session. Returns `None` when the
    /// asset is unknown or has no account attribution.
    pub fn get_asset_account_id(&self, asset_id: &str) -> Result<Option<String>, String> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT account_id FROM assets WHERE id = ?1",
            params![asset_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .map(|value| value.filter(|id| !id.is_empty()))
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })
    }

    pub(crate) fn get_asset_ownership(
        &self,
        asset_ids: &[String],
    ) -> Result<HashMap<String, CachedAssetOwnership>, String> {
        let mut ownership = HashMap::with_capacity(asset_ids.len());
        if asset_ids.is_empty() {
            return Ok(ownership);
        }
        let conn = self.open()?;
        for batch in asset_ids.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let mut statement = conn.prepare(&format!(
                "SELECT id, account_id, owner_id FROM assets WHERE id IN ({placeholders})"
            )).map_err(|error| error.to_string())?;
            let rows = statement.query_map(params_from_iter(batch), |row| {
                Ok((row.get::<_, String>(0)?, CachedAssetOwnership {
                    account_id: row.get(1)?,
                    owner_id: row.get::<_, Option<String>>(2)?.filter(|id| !id.trim().is_empty()),
                }))
            }).map_err(|error| error.to_string())?;
            for row in rows {
                let (id, cached) = row.map_err(|error| error.to_string())?;
                ownership.insert(id, cached);
            }
        }
        Ok(ownership)
    }

    pub(crate) fn cache_asset_owner(
        &self,
        asset_id: &str,
        server_url: &str,
        owner_id: &str,
    ) -> Result<(), String> {
        self.open()?.execute(
            "UPDATE assets SET owner_id=?3 WHERE id=?1 AND account_id IN
             (SELECT id FROM accounts WHERE rtrim(server_url, '/')=rtrim(?2, '/'))",
            params![asset_id, server_url, owner_id],
        ).map_err(|error| format!("[assets.owner] cache write failed asset={asset_id}: {error}"))?;
        Ok(())
    }

    /// Resolve which account a cached album belongs to, for routing album
    /// operations (share, edit) to the owning account's server session.
    pub fn get_album_account_id(&self, album_id: &str) -> Result<Option<String>, String> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT account_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .map(|value| value.filter(|id| !id.is_empty()))
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })
    }

    /// The Immich user id that owns a cached album. Unlike `account_id`, this
    /// does not depend on which signed-in account's refresh cached the album last.
    pub fn get_album_owner_id(&self, album_id: &str) -> Result<Option<String>, String> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT owner_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get::<_, String>(0),
        )
        .map(|value| Some(value).filter(|id| !id.is_empty()))
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })
    }

    /// Resolve which account a person belongs to, for routing face-thumbnail
    /// loads to the owning account's server session.
    pub fn get_person_account_id(&self, person_id: &str) -> Result<Option<String>, String> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT account_id FROM people WHERE id = ?1",
            params![person_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .map(|value| value.filter(|id| !id.is_empty()))
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })
    }

    pub fn replace_album_assets(
        &self,
        account_id: &str,
        album_id: &str,
        asset_ids: &[String],
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;

        tx.execute(
            "DELETE FROM album_assets WHERE album_id = ?1",
            params![album_id],
        )
        .map_err(|err| err.to_string())?;

        for asset_id in asset_ids {
            tx.execute(
                "INSERT INTO album_assets (album_id, asset_id, account_id) VALUES (?1, ?2, ?3)",
                params![album_id, asset_id, account_id],
            )
            .map_err(|err| err.to_string())?;
        }

        tx.commit().map_err(|err| err.to_string())
    }

    /// Replace an account's complete, successfully fetched people snapshot.
    pub fn replace_people(
        &self,
        account_id: &str,
        people: &[crate::services::immich_client::PersonSummary],
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let now = chrono::Local::now().to_rfc3339();
        tx.execute("CREATE TEMP TABLE current_people(id TEXT PRIMARY KEY)", [])
            .map_err(|err| err.to_string())?;

        for person in people {
            tx.execute("INSERT OR IGNORE INTO current_people(id) VALUES(?1)", [&person.id])
                .map_err(|err| err.to_string())?;
            tx.execute(
                "
                INSERT INTO people (id, account_id, name, is_hidden, thumbnail_path, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(id) DO UPDATE SET
                    account_id = excluded.account_id,
                    name = excluded.name,
                    is_hidden = excluded.is_hidden,
                    thumbnail_path = excluded.thumbnail_path,
                    updated_at = excluded.updated_at
                ",
                params![
                    person.id,
                    account_id,
                    person.name,
                    person.is_hidden as i32,
                    person.thumbnail_path,
                    now,
                ],
            )
            .map_err(|err| err.to_string())?;
        }

        let removed = tx.execute(
            "DELETE FROM people WHERE account_id=?1
             AND id NOT IN (SELECT id FROM current_people)",
            [account_id],
        ).map_err(|err| err.to_string())?;
        tx.execute(
            "UPDATE assets SET people=(
               SELECT GROUP_CONCAT(name, ', ') FROM (
                 SELECT DISTINCT p.name FROM people p
                 JOIN asset_people ap ON ap.person_id=p.id AND ap.account_id=p.account_id
                 WHERE ap.asset_id=assets.id AND ap.account_id=?1 AND TRIM(COALESCE(p.name,''))<>''
                 ORDER BY p.name COLLATE NOCASE
               )
             ) WHERE account_id=?1 AND EXISTS(
               SELECT 1 FROM asset_people ap WHERE ap.asset_id=assets.id AND ap.account_id=?1
               AND ap.person_id NOT IN (SELECT id FROM current_people)
             )",
            [account_id],
        ).map_err(|err| err.to_string())?;
        tx.execute(
            "DELETE FROM asset_people WHERE account_id=?1
             AND person_id NOT IN (SELECT id FROM current_people)",
            [account_id],
        ).map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())
            .map(|()| log::info!("[browsing.people] snapshot replaced account={} count={} removed={}", account_id, people.len(), removed))
    }

    pub fn replace_asset_people(
        &self,
        account_id: &str,
        asset_people: &[(String, Vec<String>)],
    ) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|err| err.to_string())?;

        for (asset_id, person_ids) in asset_people {
            tx.execute(
                "DELETE FROM asset_people WHERE asset_id = ?1",
                params![asset_id],
            )
            .map_err(|err| err.to_string())?;

            for person_id in person_ids {
                tx.execute(
                    "INSERT OR IGNORE INTO asset_people (asset_id, person_id, account_id) VALUES (?1, ?2, ?3)",
                    params![asset_id, person_id, account_id],
                )
                .map_err(|err| err.to_string())?;
            }
        }

        tx.commit().map_err(|err| err.to_string())
    }

    pub fn get_album_assets(
        &self,
        album_id: &str,
        page: u32,
        page_size: u32,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<(Vec<AssetSummary>, bool), String> {
        let conn = self.open()?;
        let offset = i64::from(page) * i64::from(page_size);
        let limit = i64::from(page_size) + 1;
        // Criteria placeholders start after ?1=album_id, ?2=limit, ?3=offset.
        let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "a.id", 4, false);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause_prefixed("a.");
        let query = format!(
            "
                SELECT
                    a.id,
                    a.original_file_name,
                    a.original_path,
                    a.file_created_at,
                    a.checksum,
                    a.asset_type,
                    a.duration,
                    a.is_favorite,
                    a.is_archived,
                    a.visibility,
                    a.rating,
                    a.width,
                    a.height,
                    a.thumbhash
                FROM album_assets aa
                JOIN assets a ON a.id = aa.asset_id
                WHERE aa.album_id = ?1{}
                ORDER BY {}
                LIMIT ?2 OFFSET ?3
                ",
            criteria_sql, order_by
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

        let mut bind: DynParams = vec![
            Box::new(album_id.to_string()),
            Box::new(limit),
            Box::new(offset),
        ];
        bind.extend(criteria_params);

        let rows = stmt
            .query_map(params_from_iter(bind.iter()), map_asset_summary)
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|err| err.to_string())?);
        }

        let has_next_page = items.len() > page_size as usize;
        if has_next_page {
            items.truncate(page_size as usize);
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok((items, has_next_page))
    }

    pub fn get_all_album_assets(
        &self,
        album_id: &str,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<Vec<AssetSummary>, String> {
        let conn = self.open()?;
        // Criteria placeholders start after ?1=album_id.
        let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "a.id", 2, false);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause_prefixed("a.");
        let query = format!(
            "
                SELECT
                    a.id,
                    a.original_file_name,
                    a.original_path,
                    a.file_created_at,
                    a.checksum,
                    a.asset_type,
                    a.duration,
                    a.is_favorite,
                    a.is_archived,
                    a.visibility,
                    a.rating,
                    a.width,
                    a.height,
                    a.thumbhash
                FROM album_assets aa
                JOIN assets a ON a.id = aa.asset_id
                WHERE aa.album_id = ?1{}
                ORDER BY {}
                ",
            criteria_sql, order_by
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

        let mut bind: DynParams = vec![Box::new(album_id.to_string())];
        bind.extend(criteria_params);

        let rows = stmt
            .query_map(params_from_iter(bind.iter()), map_asset_summary)
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|err| err.to_string())?);
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok(items)
    }

    pub fn record_recent_album(&self, album_id: &str) -> Result<(), String> {
        let conn = self.open()?;
        let account_id = conn
            .query_row(
                "SELECT account_id FROM albums WHERE id = ?1",
                params![album_id],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => {
                    format!("album not found in local cache: {album_id}")
                }
                other => other.to_string(),
            })?;
        conn.execute(
            "INSERT INTO recent_albums(account_id, album_id, last_used_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(account_id, album_id) DO UPDATE SET last_used_at=excluded.last_used_at",
            params![account_id, album_id, chrono::Local::now().to_rfc3339()],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn get_recent_albums(&self, limit: u32) -> Result<Vec<CachedAlbumSummary>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "SELECT a.id, a.album_name, a.album_thumbnail_asset_id, a.owner_id, a.shared,
                        a.created_at, a.updated_at, a.start_date, a.end_date, a.asset_count,
                        a.owner_name, a.owner_email, a.description, a.saved_local_folder_path,
                        a.account_id
                 FROM recent_albums r
                 JOIN albums a ON a.id = r.album_id AND a.account_id = r.account_id
                 ORDER BY r.last_used_at DESC LIMIT ?1",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map(params![limit.clamp(1, 20)], |row| {
                Ok(CachedAlbumSummary {
                    id: row.get(0)?,
                    album_name: row.get(1)?,
                    album_thumbnail_asset_id: row.get(2)?,
                    owner_id: row.get(3)?,
                    shared: row.get::<_, Option<i32>>(4)?.unwrap_or(0) != 0,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    start_date: row.get(7)?,
                    end_date: row.get(8)?,
                    asset_count: row.get(9)?,
                    owner_name: row.get(10)?,
                    owner_email: row.get(11)?,
                    description: row.get(12)?,
                    saved_local_folder_path: row.get(13)?,
                    account_id: row.get(14)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    pub fn get_folders_base_directory(&self, account_id: &str) -> Result<String, String> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT folders_base_directory FROM account_preferences WHERE account_id = ?1",
            params![account_id],
            |row| row.get::<_, String>(0),
        )
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(String::new()),
            other => Err(other),
        })
        .map_err(|error| error.to_string())
    }

    pub fn set_folders_base_directory(
        &self,
        account_id: &str,
        base_directory: &str,
    ) -> Result<String, String> {
        let normalized = normalize_folder_path(base_directory)?;
        let conn = self.open()?;
        if !normalized.is_empty() {
            let prefix = format!("{normalized}/");
            let mut stmt = conn
                .prepare("SELECT original_path FROM assets WHERE account_id = ?1 AND original_path IS NOT NULL AND original_path != ''")
                .map_err(|error| error.to_string())?;
            let paths = stmt
                .query_map([account_id], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            let mut found = false;
            for path in paths {
                let path = path.map_err(|error| error.to_string())?;
                if normalize_folder_path(&path).is_ok_and(|path| path.starts_with(&prefix)) {
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(
                    "Choose a folder path present in this account's local asset cache".into(),
                );
            }
        }
        conn.execute(
            "INSERT INTO account_preferences(account_id, folders_base_directory) VALUES(?1, ?2)
             ON CONFLICT(account_id) DO UPDATE SET folders_base_directory=excluded.folders_base_directory",
            params![account_id, normalized],
        )
        .map_err(|error| error.to_string())?;
        Ok(normalized)
    }

    pub fn get_unique_original_paths(&self) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT DISTINCT original_path
                FROM assets
                WHERE original_path IS NOT NULL AND original_path != ''
                ORDER BY original_path ASC
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;

        // original_path stores the full file path (e.g. /dir/file.jpg).
        // Extract the unique parent directories so the frontend can build the folder tree.
        let mut dir_set = std::collections::BTreeSet::new();
        for row in rows {
            let file_path = row.map_err(|err| err.to_string())?;
            // Cached paths belong to the server, not the desktop host's filesystem.
            let file_path = file_path.replace('\\', "/");
            if let Some((parent_str, _)) = file_path.rsplit_once('/') {
                let parent_str = if parent_str.is_empty() {
                    "/"
                } else {
                    parent_str
                };
                if !parent_str.is_empty() && parent_str != "." {
                    dir_set.insert(parent_str.to_string());
                }
            }
        }

        Ok(dir_set.into_iter().collect())
    }

    /// Pages the cached assets of a folder. With `recursive` the folder's whole
    /// subtree is included (Phone Photos); otherwise only direct children (Folders).
    pub fn get_folder_assets(
        &self,
        path: &str,
        page: u32,
        page_size: u32,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
        recursive: bool,
    ) -> Result<(Vec<AssetSummary>, bool), String> {
        let conn = self.open()?;
        let offset = i64::from(page) * i64::from(page_size);
        let limit = i64::from(page_size) + 1;
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();

        // original_path stores the full file path (e.g. /dir/file.jpg).
        // Match assets under `path` by checking:
        //   - the path starts with "{path}/"
        //   - unless recursive, the remainder after "{path}/" contains no "/"
        let mut items = Vec::new();

        if path == "/" {
            // Root: match paths with exactly one segment, e.g. /file.jpg
            // Criteria placeholders start after ?1=limit, ?2=offset.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 3, false);
            let root_clause = root_folder_clause(recursive);
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE {}{}
                    ORDER BY {}
                    LIMIT ?1 OFFSET ?2
                    ",
                root_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![Box::new(limit), Box::new(offset)];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;
            for row in rows {
                items.push(row.map_err(|err| err.to_string())?);
            }
        } else {
            // Non-root: match paths starting with "{path}/" (and, unless recursive,
            // whose remainder has no "/").
            let path_prefix = format!("{}/", path);
            // 1-based position of the first character after the prefix (for substr)
            let remaining_start = (path_prefix.chars().count() + 1) as i64;
            // Criteria placeholders start after ?1=like, ?2=remaining, ?3=limit, ?4=offset.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 5, false);
            let child_clause = direct_child_clause(recursive);

            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE substr(replace(original_path, char(92), '/'), 1, ?2 - 1) = ?1{}{}
                    ORDER BY {}
                    LIMIT ?3 OFFSET ?4
                    ",
                child_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![
                Box::new(path_prefix),
                Box::new(remaining_start),
                Box::new(limit),
                Box::new(offset),
            ];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;
            for row in rows {
                items.push(row.map_err(|err| err.to_string())?);
            }
        }

        let has_next_page = items.len() > page_size as usize;
        if has_next_page {
            items.truncate(page_size as usize);
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok((items, has_next_page))
    }

    /// All cached assets of a folder for the canvas layout; `recursive` matches
    /// [`Self::get_folder_assets`].
    pub fn get_all_folder_assets(
        &self,
        path: &str,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
        recursive: bool,
    ) -> Result<Vec<AssetSummary>, String> {
        let conn = self.open()?;
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();

        let mut items = Vec::new();

        if path == "/" {
            // No positional params; criteria placeholders start at ?1.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 1, false);
            let root_clause = root_folder_clause(recursive);
            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE {}{}
                    ORDER BY {}
                    ",
                root_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let rows = stmt
                .query_map(params_from_iter(criteria_params.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;
            for row in rows {
                items.push(row.map_err(|err| err.to_string())?);
            }
        } else {
            let path_prefix = format!("{}/", path);
            let remaining_start = (path_prefix.chars().count() + 1) as i64;
            // Criteria placeholders start after ?1=like, ?2=remaining.
            let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 3, false);
            let child_clause = direct_child_clause(recursive);

            let query = format!(
                "
                    SELECT
                        id,
                        original_file_name,
                        original_path,
                        file_created_at,
                        checksum,
                        asset_type,
                        duration,
                        is_favorite,
                        is_archived,
                        visibility,
                        rating,
                        width,
                        height,
                        thumbhash
                    FROM assets
                    WHERE substr(replace(original_path, char(92), '/'), 1, ?2 - 1) = ?1{}{}
                    ORDER BY {}
                    ",
                child_clause, criteria_sql, order_by
            );
            let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

            let mut bind: DynParams = vec![Box::new(path_prefix), Box::new(remaining_start)];
            bind.extend(criteria_params);

            let rows = stmt
                .query_map(params_from_iter(bind.iter()), map_asset_summary)
                .map_err(|err| err.to_string())?;
            for row in rows {
                items.push(row.map_err(|err| err.to_string())?);
            }
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok(items)
    }

    pub fn get_calendar_assets(
        &self,
        year: i32,
        month: u32,
        page: u32,
        page_size: u32,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<(Vec<AssetSummary>, bool), String> {
        let conn = self.open()?;
        let offset = i64::from(page) * i64::from(page_size);
        let limit = i64::from(page_size) + 1;
        let month_key = format!("{:04}-{:02}", year, month);
        // Criteria placeholders start after ?1=month_key, ?2=limit, ?3=offset.
        let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 4, false);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();
        let query = format!(
            "
                SELECT
                    id,
                    original_file_name,
                    original_path,
                    file_created_at,
                    checksum,
                    asset_type,
                    duration,
                    is_favorite,
                    is_archived,
                    visibility,
                    rating,
                    width,
                    height,
                    thumbhash
                FROM assets
                WHERE file_created_at IS NOT NULL AND substr(file_created_at, 1, 7) = ?1{}
                ORDER BY {}
                LIMIT ?2 OFFSET ?3
                ",
            criteria_sql, order_by
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

        let mut bind: DynParams = vec![Box::new(month_key), Box::new(limit), Box::new(offset)];
        bind.extend(criteria_params);

        let rows = stmt
            .query_map(params_from_iter(bind.iter()), map_asset_summary)
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|err| err.to_string())?);
        }

        let has_next_page = items.len() > page_size as usize;
        if has_next_page {
            items.truncate(page_size as usize);
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok((items, has_next_page))
    }

    pub fn get_all_calendar_assets(
        &self,
        year: i32,
        month: u32,
        criteria: Option<&AssetFilterCriteria>,
        sort: Option<&SortParams>,
    ) -> Result<Vec<AssetSummary>, String> {
        let conn = self.open()?;
        let month_key = format!("{:04}-{:02}", year, month);
        // Criteria placeholders start after ?1=month_key.
        let (criteria_sql, criteria_params) = criteria_filter(&conn, criteria, "id", 2, false);
        let default_sort = SortParams::default();
        let sort = sort.unwrap_or(&default_sort);
        let order_by = sort.order_by_clause();
        let query = format!(
            "
                SELECT
                    id,
                    original_file_name,
                    original_path,\n                    file_created_at,
                    checksum,
                    asset_type,
                    duration,
                    is_favorite,
                    is_archived,
                    visibility,
                    rating,
                    width,
                    height,
                    thumbhash
                FROM assets
                WHERE file_created_at IS NOT NULL AND substr(file_created_at, 1, 7) = ?1{}
                ORDER BY {}
                ",
            criteria_sql, order_by
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;

        let mut bind: DynParams = vec![Box::new(month_key)];
        bind.extend(criteria_params);

        let rows = stmt
            .query_map(params_from_iter(bind.iter()), map_asset_summary)
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|err| err.to_string())?);
        }

        self.populate_cached_asset_metadata(&mut items)?;

        Ok(items)
    }

    /// Distinct, non-empty camera (EXIF model) names among the assets in the
    /// given view scope, sorted case-insensitively. Powers the Camera filter
    /// dropdown.
    pub fn get_cameras_in_scope(&self, scope: &ViewScope) -> Result<Vec<String>, String> {
        let conn = self.open()?;
        let (scope_sql, scope_params) = scope_asset_ids_query(scope);
        let query = format!(
            "
                SELECT DISTINCT a.camera
                FROM assets a
                WHERE a.id IN ({})
                  AND a.camera IS NOT NULL
                  AND TRIM(a.camera) != ''
                ORDER BY a.camera COLLATE NOCASE ASC
                ",
            scope_sql
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params_from_iter(scope_params.iter()), |row| {
                row.get::<_, String>(0)
            })
            .map_err(|err| err.to_string())?;

        let mut cameras = Vec::new();
        for row in rows {
            cameras.push(row.map_err(|err| err.to_string())?);
        }

        Ok(cameras)
    }

    /// Named, visible people that appear in at least one asset within the given
    /// view scope, sorted case-insensitively by name. Powers the People filter
    /// dropdown.
    pub fn get_people_in_scope(
        &self,
        scope: &ViewScope,
    ) -> Result<Vec<crate::services::immich_client::PersonSummary>, String> {
        let conn = self.open()?;
        let (scope_sql, scope_params) = scope_asset_ids_query(scope);
        let query = format!(
            "
                SELECT p.id, p.name, p.is_hidden, p.thumbnail_path
                FROM people p
                WHERE COALESCE(p.is_hidden, 0) = 0
                  AND p.name IS NOT NULL
                  AND TRIM(p.name) != ''
                  AND p.id IN (
                    SELECT ap.person_id
                    FROM asset_people ap
                    WHERE ap.asset_id IN ({})
                  )
                ORDER BY p.name COLLATE NOCASE ASC
                ",
            scope_sql
        );
        let mut stmt = conn.prepare(&query).map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params_from_iter(scope_params.iter()), |row| {
                Ok(crate::services::immich_client::PersonSummary {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    is_hidden: row.get::<_, Option<i32>>(2)?.unwrap_or(0) != 0,
                    thumbnail_path: row.get(3)?,
                })
            })
            .map_err(|err| err.to_string())?;

        let mut people = Vec::new();
        for row in rows {
            people.push(row.map_err(|err| err.to_string())?);
        }

        Ok(people)
    }

    pub fn get_timeline_months(
        &self,
    ) -> Result<(Option<String>, Option<String>, Vec<String>), String> {
        let conn = self.open()?;

        let mut stmt = conn
            .prepare(
                "
                SELECT DISTINCT substr(file_created_at, 1, 7) AS month_key
                FROM assets
                WHERE file_created_at IS NOT NULL
                  AND length(file_created_at) >= 7
                ORDER BY month_key DESC
                ",
            )
            .map_err(|err| err.to_string())?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;

        let mut months = Vec::new();
        for row in rows {
            months.push(row.map_err(|err| err.to_string())?);
        }

        let newest_month = months.first().cloned();
        let oldest_month = months.last().cloned();

        Ok((newest_month, oldest_month, months))
    }

    pub fn get_settings(&self) -> Result<Settings, String> {
        let conn = self.open()?;

        let mut stmt = conn
            .prepare("SELECT value FROM settings WHERE key = ?1")
            .map_err(|err| err.to_string())?;

        let home = dirs_home()
            .filter(|path| path.exists())
            .ok_or_else(|| "Could not determine home directory".to_string())?;

        let thumbnail_cache_path = home.join(".config/immich-local-app/thumbnails");
        let video_cache_path = home.join(".config/immich-local-app/videos");

        let live_photo_autoplay = stmt
            .query_row(params!["live_photo_autoplay"], |row| {
                row.get::<_, String>(0)
            })
            .map(|v| v == "true")
            .unwrap_or(true);

        let locale = stmt
            .query_row(params!["locale"], |row| row.get::<_, String>(0))
            .map(|v| normalize_locale(&v))
            .unwrap_or_else(|_| {
                let detected = detect_system_locale();
                log::info!("[i18n.locale] locale setting missing, defaulting to {detected}");
                detected
            });

        let user_local_folder_path = stmt
            .query_row(params!["user_local_folder_path"], |row| {
                row.get::<_, String>(0)
            })
            .unwrap_or_default();

        let menu_items = stmt
            .query_row(params!["menu_items"], |row| row.get::<_, String>(0))
            .ok()
            .map(|raw| parse_menu_preferences(&raw))
            .unwrap_or_else(default_menu_preferences);

        let my_photos_rules = stmt
            .query_row(params!["my_photos_rules"], |row| row.get::<_, String>(0))
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<MyPhotosRule>>(&raw).ok())
            .unwrap_or_default();

        let recent_albums_limit = stmt
            .query_row(params!["recent_albums_limit"], |row| {
                row.get::<_, String>(0)
            })
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| (1..=20).contains(value))
            .unwrap_or(5);

        let phone_photos_folder_path = stmt
            .query_row(params!["phone_photos_folder_path"], |row| {
                row.get::<_, String>(0)
            })
            .unwrap_or_default();
        let phone_photos_info_visible = stmt
            .query_row(params!["phone_photos_info_visible"], |row| {
                row.get::<_, String>(0)
            })
            .map(|value| value != "false")
            .unwrap_or(true);
        let phone_photos_info_title = stmt
            .query_row(params!["phone_photos_info_title"], |row| {
                row.get::<_, String>(0)
            })
            .unwrap_or_default();
        let phone_photos_info_description = stmt
            .query_row(params!["phone_photos_info_description"], |row| {
                row.get::<_, String>(0)
            })
            .unwrap_or_default();
        let keyboard_shortcuts = stmt
            .query_row(params!["keyboard_shortcuts"], |row| row.get::<_, String>(0))
            .ok()
            .map(|raw| parse_keyboard_shortcuts(&raw))
            .unwrap_or_default();

        Ok(Settings {
            album_creation: stmt
                .query_row(params!["album_creation"], |row| row.get::<_, String>(0))
                .optional()
                .map_err(|error| format!("[albums.settings] read failed: {error}"))?
                .map(|raw| serde_json::from_str(&raw))
                .transpose()
                .map_err(|error| format!("[albums.settings] invalid preferences: {error}"))?
                .flatten(),
            delete_behavior: stmt.query_row(params!["delete_behavior"], |row| row.get::<_, String>(0))
                .ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default(),
            locale,
            live_photo_autoplay,
            thumbnail_cache_path: thumbnail_cache_path.to_string_lossy().to_string(),
            video_cache_path: video_cache_path.to_string_lossy().to_string(),
            user_local_folder_path,
            menu_items,
            my_photos_rules,
            recent_albums_limit,
            phone_photos_folder_path,
            phone_photos_info_visible,
            phone_photos_info_title,
            phone_photos_info_description,
            keyboard_shortcuts,
        })
    }

    pub fn update_settings(&self, settings: &Settings) -> Result<Settings, String> {
        let changed_album_preferences =
            self.get_settings()?.album_creation != settings.album_creation;
        if let Some(preferences) = settings.album_creation.as_ref()
            .filter(|_| changed_album_preferences)
        {
            if self.get_account(&preferences.owner_account_id)?.is_none() {
                log::error!("[albums.settings] owner account no longer exists");
                return Err("Album owner account no longer exists. Choose an owner in Settings > Albums.".into());
            }
            if preferences.editor_user_ids.iter().any(|id| id.trim().is_empty()) {
                log::error!("[albums.settings] empty editor user ID");
                return Err("Album editors must have a valid user ID.".into());
            }
        }
        let phone_photos_folder_path = normalize_folder_path(&settings.phone_photos_folder_path)
            .map_err(|error| {
                log::warn!("[phone_photos:settings] rejected folder path: {error}");
                error
            })?;
        let conn = self.open()?;
        conn.execute(
            "INSERT OR REPLACE INTO settings(key,value) VALUES('album_creation',?1)",
            [serde_json::to_string(&settings.album_creation).map_err(|error| error.to_string())?],
        )
        .map_err(|error| {
            log::error!("[albums.settings] save failed: {error}");
            error.to_string()
        })?;
        log::info!(
            "[albums.settings] saved owner_account_id={:?} editor_count={}",
            settings.album_creation.as_ref().map(|value| &value.owner_account_id),
            settings.album_creation.as_ref().map_or(0, |value| value.editor_user_ids.len())
        );
        conn.execute(
            "INSERT OR REPLACE INTO settings(key,value) VALUES('delete_behavior',?1)",
            [serde_json::to_string(&settings.delete_behavior).map_err(|e| e.to_string())?],
        ).map_err(|e| e.to_string())?;
        log::info!("[assets.delete] saved app-wide behavior={:?}", settings.delete_behavior);
        let locale = normalize_locale(&settings.locale);
        log::info!("[i18n.locale] persisting locale={locale}");

        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('locale', ?1)",
            params![locale],
        )
        .map_err(|err| err.to_string())?;

        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('live_photo_autoplay', ?1)",
            params![settings.live_photo_autoplay.to_string()],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('user_local_folder_path', ?1)",
            params![settings.user_local_folder_path],
        )
        .map_err(|err| err.to_string())?;
        let menu_items_json =
            serde_json::to_string(&settings.menu_items).map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('menu_items', ?1)",
            params![menu_items_json],
        )
        .map_err(|err| err.to_string())?;
        let my_photos_rules_json =
            serde_json::to_string(&settings.my_photos_rules).map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('my_photos_rules', ?1)",
            params![my_photos_rules_json],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('recent_albums_limit', ?1)",
            params![settings.recent_albums_limit.clamp(1, 20).to_string()],
        )
        .map_err(|err| err.to_string())?;

        let phone_photos_info_title = settings.phone_photos_info_title.trim().to_string();
        let phone_photos_info_description = settings.phone_photos_info_description.trim().to_string();
        for (key, value) in [
            ("phone_photos_folder_path", phone_photos_folder_path.as_str()),
            (
                "phone_photos_info_visible",
                if settings.phone_photos_info_visible { "true" } else { "false" },
            ),
            ("phone_photos_info_title", phone_photos_info_title.as_str()),
            (
                "phone_photos_info_description",
                phone_photos_info_description.as_str(),
            ),
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(|err| err.to_string())?;
        }
        log::info!(
            "[phone_photos:settings] saved folder_path={:?} info_visible={} custom_title={} custom_description={}",
            phone_photos_folder_path,
            settings.phone_photos_info_visible,
            !phone_photos_info_title.is_empty(),
            !phone_photos_info_description.is_empty()
        );

        let keyboard_shortcuts = sanitize_keyboard_shortcuts(&settings.keyboard_shortcuts);
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('keyboard_shortcuts', ?1)",
            params![serde_json::to_string(&keyboard_shortcuts).map_err(|err| err.to_string())?],
        )
        .map_err(|err| {
            log::error!("[shortcuts.settings] save failed: {err}");
            err.to_string()
        })?;
        log::info!(
            "[shortcuts.settings] saved overrides for {} actions",
            keyboard_shortcuts.len()
        );

        self.get_settings()
    }

    pub fn init_sync_state(&self, total_assets: i32) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();
        let sync_id = "default";

        conn.execute(
            "
            INSERT OR REPLACE INTO sync_state (
                id, total_assets, processed_assets, is_syncing, created_at, updated_at
            )
            VALUES (?1, ?2, 0, 1, ?3, ?3)
            ",
            params![sync_id, total_assets, now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn resume_sync_state(&self, total_assets: i32) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state
            SET total_assets = ?1, is_syncing = 1, updated_at = ?2
            WHERE id = 'default'
            ",
            params![total_assets, now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn get_sync_state(&self) -> Result<SyncState, String> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "
                SELECT id, total_assets, processed_assets, is_syncing, 
                       last_sync_completed_at, last_checked_at, check_status, created_at, updated_at
                FROM sync_state WHERE id = 'default'
                ",
            )
            .map_err(|err| err.to_string())?;

        let sync_state = stmt
            .query_row([], |row| {
                Ok(SyncState {
                    id: row.get(0)?,
                    total_assets: row.get(1)?,
                    processed_assets: row.get(2)?,
                    is_syncing: row.get::<_, i32>(3)? != 0,
                    last_sync_completed_at: row.get(4)?,
                    last_checked_at: row.get(5)?,
                    check_status: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                })
            })
            .or_else(|_: rusqlite::Error| {
                // Return a default sync state if none exists
                let now = chrono::Local::now().to_rfc3339();
                Ok::<SyncState, rusqlite::Error>(SyncState {
                    id: "default".to_string(),
                    total_assets: 0,
                    processed_assets: 0,
                    is_syncing: false,
                    last_sync_completed_at: None,
                    last_checked_at: None,
                    check_status: "idle".to_string(),
                    created_at: now.clone(),
                    updated_at: now,
                })
            })
            .map_err(|err| err.to_string())?;

        Ok(sync_state)
    }

    pub fn update_sync_progress(&self, processed_assets: i32) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET processed_assets = ?1, updated_at = ?2
            WHERE id = 'default'
            ",
            params![processed_assets, now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn complete_sync(&self) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET is_syncing = 0, last_sync_completed_at = ?1, updated_at = ?1
            WHERE id = 'default'
            ",
            params![now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    /// Mark an in-progress sync as stopped without marking it complete. Clears
    /// `is_syncing` so the UI stops showing progress, but intentionally leaves
    /// `processed_assets` and `last_sync_completed_at` untouched so the sync can
    /// be resumed later from the last persisted page boundary.
    pub fn cancel_sync(&self) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET is_syncing = 0, updated_at = ?1
            WHERE id = 'default'
            ",
            params![now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn start_check(&self) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET check_status = 'checking', updated_at = ?1
            WHERE id = 'default'
            ",
            params![now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn complete_check(&self, new_total: i32) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET check_status = 'idle', last_checked_at = ?1, total_assets = ?2, updated_at = ?1
            WHERE id = 'default'
            ",
            params![now, new_total],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }

    pub fn fail_check(&self) -> Result<SyncState, String> {
        let conn = self.open()?;
        let now = chrono::Local::now().to_rfc3339();

        conn.execute(
            "
            UPDATE sync_state 
            SET check_status = 'error', updated_at = ?1
            WHERE id = 'default'
            ",
            params![now],
        )
        .map_err(|err| err.to_string())?;

        self.get_sync_state()
    }
}

fn dirs_home() -> Option<PathBuf> {
    crate::util::home_dir()
}

fn map_asset_summary(row: &rusqlite::Row<'_>) -> Result<AssetSummary, rusqlite::Error> {
    Ok(AssetSummary {
        id: row.get(0)?,
        owner_id: None,
        stack_count: None,
        stack_original_id: None,
        is_stack_secondary: false,
        original_file_name: row.get(1)?,
        original_path: row.get(2)?,
        file_created_at: row.get(3)?,
        checksum: row.get(4)?,
        r#type: row.get(5)?,
        duration: row.get(6)?,
        live_photo_video_id: None,
        is_favorite: row.get::<_, Option<i32>>(7)?.unwrap_or(0) != 0,
        is_archived: row.get::<_, Option<i32>>(8)?.unwrap_or(0) != 0,
        is_trashed: false,
        visibility: row.get(9)?,
        rating: row.get(10)?,
        width: row.get(11)?,
        height: row.get(12)?,
        thumbhash: row.get(13)?,
    })
}

fn map_asset_summary_extended(
    row: &rusqlite::Row<'_>,
) -> Result<AssetSummaryExtended, rusqlite::Error> {
    Ok(AssetSummaryExtended {
        owner_id: row.get(28)?,
        stack: None,
        live_photo_video_id: row.get(27)?,
        id: row.get(0)?,
        original_file_name: row.get(1)?,
        description: row.get(2)?,
        original_path: row.get(3)?,
        file_created_at: row.get(4)?,
        checksum: row.get(5)?,
        r#type: row.get(6)?,
        duration: row.get(7)?,
        is_favorite: row.get::<_, Option<i32>>(8)?.unwrap_or(0) != 0,
        is_archived: row.get::<_, Option<i32>>(9)?.unwrap_or(0) != 0,
        visibility: row.get(10)?,
        rating: row.get(11)?,
        width: row.get(12)?,
        height: row.get(13)?,
        thumbhash: row.get(14)?,
        camera: row.get(15)?,
        lens: row.get(16)?,
        file_size_bytes: row.get(17)?,
        file_extension: row.get(18)?,
        people: row.get(19)?,
        tags: row.get(20)?,
        exif_info_json: row.get(21)?,
        is_my_photo: false,
        account_id: row.get::<_, Option<String>>(22)?.unwrap_or_default(),
        thumbnail_local: row.get::<_, Option<i32>>(23)?.unwrap_or(0) != 0,
        preview_local: row.get::<_, Option<i32>>(24)?.unwrap_or(0) != 0,
        full_resolution_local: row.get::<_, Option<i32>>(25)?.unwrap_or(0) != 0,
        account_name: row.get(26)?,
    })
}

/// Folds the free-form search box value into the criteria `query` so it is
/// parsed by the structured metadata search in `criteria_filter`.
fn criteria_with_search(
    search: Option<&str>,
    criteria: Option<&AssetFilterCriteria>,
) -> Option<AssetFilterCriteria> {
    let term = search?.trim();
    if term.is_empty() {
        return None;
    }
    let mut merged = criteria.cloned().unwrap_or_default();
    merged.query = Some(match merged.query.as_deref().map(str::trim) {
        Some(existing) if !existing.is_empty() => format!("{} {}", existing, term),
        _ => term.to_string(),
    });
    Some(merged)
}

fn asset_filter_where_clause(filter: Option<&str>) -> &'static str {
    match filter
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("all")
        .to_ascii_lowercase()
        .as_str()
    {
        "favorites" => {
            "id NOT IN (SELECT t.asset_id FROM trashed_assets t JOIN assets owner ON owner.id=t.asset_id AND owner.account_id=t.account_id) AND is_favorite = 1 AND COALESCE(is_archived, 0) = 0 AND LOWER(COALESCE(visibility, '')) != 'archive'"
        }
        "archived" => {
            "id NOT IN (SELECT t.asset_id FROM trashed_assets t JOIN assets owner ON owner.id=t.asset_id AND owner.account_id=t.account_id) AND (COALESCE(is_archived, 0) = 1 OR LOWER(COALESCE(visibility, '')) = 'archive')"
        }
        "trashed" => "id IN (SELECT t.asset_id FROM trashed_assets t JOIN assets owner ON owner.id=t.asset_id AND owner.account_id=t.account_id)",
        _ => "id NOT IN (SELECT t.asset_id FROM trashed_assets t JOIN assets owner ON owner.id=t.asset_id AND owner.account_id=t.account_id)",
    }
}

#[cfg(test)]
mod account_local_navigation_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_db_path(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        std::env::current_dir()
            .expect("working directory")
            .join(format!(
                ".test-{name}-{}-{nonce}.sqlite",
                std::process::id()
            ))
    }

    fn cleanup_db(path: &PathBuf) {
        let _ = fs::remove_file(path);
    }

    #[test]
    fn account_server_url_preserves_account_cache_and_offline_credentials() {
        let path = test_db_path("account-server-url");
        let db = Database::test_database(path.clone()).unwrap();
        let account = db.upsert_account(
            "https://old.example", "user", Some("Name"), Some("user@example.test"), "api_key", "key",
        ).unwrap();
        db.save_auth_credentials(&account.server_url, &account.token).unwrap();
        let conn = db.open().unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (asset_id, account_id, kind, payload_json, created_at)
             VALUES ('photo', ?1, 'favorite', 'true', 'now')",
            params![account.id],
        ).unwrap();
        let asset: AssetSummary = serde_json::from_value(serde_json::json!({
            "id": "photo", "originalFileName": "photo.jpg",
            "fileCreatedAt": "2026-01-01T12:00:00Z", "type": "IMAGE"
        })).unwrap();
        db.upsert_assets(&account.id, &[asset]).unwrap();
        let updated = db.update_account_server_url(&account.id, "  https://new.example/immich///  ").unwrap();
        assert_eq!(updated.server_url, "https://new.example/immich");
        assert_eq!(updated.id, account.id);
        assert_eq!(updated.token, account.token);
        assert_eq!(updated.user_id, account.user_id);
        assert_eq!(updated.user_email, account.user_email);
        assert_eq!(updated.created_at, account.created_at);
        assert!(updated.is_primary);
        assert_eq!(db.get_auth_credentials().unwrap(), Some((updated.server_url.clone(), "key".into(), false)));
        assert_eq!(db.get_user_info().unwrap(), Some(("user".into(), Some("Name".into()))));
        for table in ["assets", "pending_mutations"] {
            let count: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE account_id = ?1"),
                params![account.id], |row| row.get(0),
            ).unwrap();
            assert_eq!(count, 1);
        }
        drop(conn);
        drop(db);
        let reopened = Database::test_database(path.clone()).unwrap();
        assert_eq!(reopened.get_account(&account.id).unwrap().unwrap().server_url, updated.server_url);
        drop(reopened);
        cleanup_db(&path);
    }

    #[test]
    fn account_server_url_secondary_change_keeps_primary_session_aligned() {
        let path = test_db_path("account-server-url-secondary");
        let db = Database::test_database(path.clone()).unwrap();
        let first = db.upsert_account("https://first.example", "first", Some("First"), None, "api_key", "key").unwrap();
        db.save_auth_credentials(&first.server_url, &first.token).unwrap();
        for auth_type in ["oauth", "password"] {
            let primary = db.upsert_account(&format!("https://{auth_type}.example"), "primary", None, None, auth_type, "session").unwrap();
            db.set_primary_account(&primary.id).unwrap();
            db.update_account_server_url(&first.id, "https://secondary.example").unwrap();
            assert_eq!(db.get_account(&primary.id).unwrap().unwrap().server_url, primary.server_url);
            assert_eq!(db.get_auth_credentials().unwrap(), Some((primary.server_url, "session".into(), true)));
            assert_eq!(db.get_user_info().unwrap(), Some(("primary".into(), None)));
            let updated = db.update_account_server_url(&primary.id, &format!("https://{auth_type}-new.example")).unwrap();
            assert_eq!(db.get_auth_credentials().unwrap(), Some((updated.server_url, "session".into(), true)));
        }
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn account_server_url_rejects_invalid_addresses_duplicates_and_missing_accounts() {
        let path = test_db_path("account-server-url-invalid");
        let db = Database::test_database(path.clone()).unwrap();
        let first = db.upsert_account("https://first.example", "user", None, None, "api_key", "key").unwrap();
        db.upsert_account("https://second.example", "user", None, None, "api_key", "other").unwrap();
        for invalid in [
            "", "not a URL", "ftp://example.test", "file:///tmp/server",
            "https://name:secret@example.test", "https://example.test?token=secret",
            "https://example.test/#fragment", "https://second.example/",
        ] {
            assert!(db.update_account_server_url(&first.id, invalid).is_err(), "{invalid}");
            assert_eq!(db.get_account(&first.id).unwrap().unwrap().server_url, first.server_url);
        }
        assert!(db.update_account_server_url("missing", "https://new.example").is_err());
        // Different users may legitimately use the same endpoint.
        let different_user = db.upsert_account("https://third.example", "other-user", None, None, "api_key", "key2").unwrap();
        assert!(db.update_account_server_url(&different_user.id, "http://localhost:2283/immich/").is_ok());
        assert!(db.update_account_server_url(&different_user.id, "https://first.example").is_ok());
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn account_server_url_rolls_back_if_session_settings_cannot_be_saved() {
        let path = test_db_path("account-server-url-rollback");
        let db = Database::test_database(path.clone()).unwrap();
        let account = db.upsert_account("https://old.example", "user", None, None, "api_key", "key").unwrap();
        db.save_auth_credentials(&account.server_url, &account.token).unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_url BEFORE INSERT ON settings
             WHEN NEW.key = 'server_url' BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;",
        ).unwrap();
        assert!(db.update_account_server_url(&account.id, "https://new.example").is_err());
        assert_eq!(db.get_account(&account.id).unwrap().unwrap().server_url, account.server_url);
        assert_eq!(db.get_auth_credentials().unwrap(), Some((account.server_url, "key".into(), false)));
        drop(conn);
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn full_timeline_loads_from_cache_within_startup_budget() {
        let path = test_db_path("timeline-startup");
        let db = Database::test_database(path.clone()).unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
             INSERT INTO assets (id, account_id, original_file_name, file_created_at,
                 asset_type, width, height, updated_at)
             SELECT printf('photo-%05d', i), 'account', printf('photo-%05d.jpg', i),
                 strftime('%Y-%m-%dT12:00:00Z', '2026-01-01', printf('-%d days', i/20)),
                 'IMAGE', 4000, 3000, 0 FROM n;",
        ).unwrap();
        drop(conn);
        let budget = std::time::Duration::from_secs(1);
        let mut elapsed = std::time::Duration::MAX;
        let (mut count, mut sections, mut laid_out) = (0, 0, 0usize);
        // Best of three keeps a busy shared CI runner from failing a real fix;
        // restoring per-asset hydration (~1.6s here) still misses every attempt.
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let assets = db.get_grid_layout_assets(None, None, None, None).unwrap();
            count = assets.len();
            let layout = crate::commands::assets::calculate_grid_layout(assets, 1400.0).unwrap();
            elapsed = elapsed.min(started.elapsed());
            sections = layout.sections.len();
            laid_out = layout.sections.iter().flat_map(|section| &section.rows)
                .map(|row| row.items.len()).sum();
            if elapsed < budget {
                break;
            }
        }
        drop(db);
        cleanup_db(&path);
        eprintln!("cached timeline: {count} assets in {elapsed:?}");
        assert_eq!(count, 20000);
        assert_eq!(laid_out, count);
        assert!(sections >= 1000, "include all cached dates before pagination");
        assert!(elapsed < budget, "full timeline took {elapsed:?}");
    }

    #[test]
    fn lightweight_layout_preserves_filters_sort_and_cached_geometry() {
        let path = test_db_path("grid-layout");
        let db = Database::test_database(path.clone()).unwrap();
        let assets: Vec<AssetSummary> = (0..10).map(|i| serde_json::from_value(serde_json::json!({
            "id":format!("photo-{i}"), "originalFileName":format!("photo-{i}.jpg"),
            "fileCreatedAt":format!("2026-10-{:02}T12:00:00Z", i+1),
            "type":"IMAGE", "width":4000+i, "height":3000, "thumbhash":"hash",
            "isFavorite":i%2==0, "isArchived":i==8, "visibility":if i==7 {"archive"} else {"timeline"},
            "rating":i%5+1, "livePhotoVideoId":if i==0 {Some("motion")} else {None}
        })).unwrap()).collect();
        db.upsert_assets("account", &assets).unwrap();
        let video: AssetSummary = serde_json::from_value(serde_json::json!({
            "id":"motion", "originalFileName":"motion.mov", "type":"VIDEO"
        })).unwrap();
        db.upsert_assets("account", &[video]).unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "INSERT INTO trashed_assets VALUES ('photo-9', 'account');
             UPDATE assets SET is_stack_secondary=1 WHERE id='photo-6';"
        ).unwrap();
        drop(conn);
        for filter in ["all", "favorites", "archived", "trashed"] {
            for field in ["date_captured", "filename"] {
                for direction in ["asc", "desc"] {
                    for search in [None, Some("photo-1")] {
                        for criteria in [
                            AssetFilterCriteria::default(),
                            AssetFilterCriteria { rating:Some(3), rating_mode:Some("gte".into()), ..Default::default() },
                            AssetFilterCriteria { account_id:Some("other".into()), ..Default::default() },
                        ] {
                            let sort = SortParams {field:Some(field.into()), direction:Some(direction.into())};
                            let expected = db.get_all_assets(search, Some(filter), Some(&criteria), Some(&sort)).unwrap();
                            let expected: Vec<_> = expected.into_iter().filter(|asset| {
                                matches!(filter, "archived" | "trashed") ||
                                (!asset.is_archived && !asset.is_trashed && asset.visibility.as_deref() != Some("archive"))
                            }).collect();
                            let actual = db.get_grid_layout_assets(search, Some(filter), Some(&criteria), Some(&sort)).unwrap();
                            assert_eq!(actual.iter().map(|asset| &asset.id).collect::<Vec<_>>(),
                                expected.iter().map(|asset| &asset.id).collect::<Vec<_>>());
                            for (actual, expected) in actual.iter().zip(&expected) {
                                assert_eq!(actual.width, expected.width);
                                assert_eq!(actual.height, expected.height);
                                assert_eq!(actual.thumbhash, expected.thumbhash);
                                assert_eq!(actual.file_created_at, expected.file_created_at);
                                assert_eq!(actual.r#type, expected.r#type);
                            }
                        }
                    }
                }
            }
        }
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn ownership_migration_and_upserts_preserve_authoritative_owner() {
        let path = test_db_path("asset-owner");
        let db = Database::test_database(path.clone()).unwrap();
        let mut photo: AssetSummary = serde_json::from_value(serde_json::json!({
            "id": "photo", "originalFileName": "photo.jpg", "ownerId": "owner"
        })).unwrap();
        db.upsert_assets("reader", &[photo.clone()]).unwrap();
        assert_eq!(db.get_asset_summary("photo").unwrap().unwrap().owner_id.as_deref(), Some("owner"));
        photo.owner_id = None;
        db.upsert_assets("another-reader", &[photo.clone()]).unwrap();
        let mut enriched = crate::commands::sync::to_enriched_asset_record(photo, None).asset;
        enriched.owner_id = Some(" ".into());
        db.upsert_assets_with_metadata("reader", &[enriched.clone()]).unwrap();
        assert_eq!(db.get_asset_details("photo").unwrap().unwrap().owner_id.as_deref(), Some("owner"));
        enriched.owner_id = Some("updated-owner".into());
        db.upsert_assets_with_metadata("reader", &[enriched]).unwrap();
        assert_eq!(db.get_asset_summary("photo").unwrap().unwrap().owner_id.as_deref(), Some("updated-owner"));
        db.open().unwrap().execute_batch("ALTER TABLE assets DROP COLUMN owner_id").unwrap();
        drop(db);
        for _ in 0..2 {
            let db = Database::test_database(path.clone()).unwrap();
            let photo = db.get_asset_summary("photo").unwrap().unwrap();
            assert_eq!(photo.original_file_name, "photo.jpg");
            assert!(photo.owner_id.is_none());
        }
        cleanup_db(&path);
    }

    #[test]
    fn ownership_is_not_carried_to_a_different_server_on_either_upsert_path() {
        let path = test_db_path("asset-owner-servers");
        let db = Database::test_database(path.clone()).unwrap();
        let first = db.upsert_account("http://first.invalid", "reader", None, None, "api_key", "key").unwrap();
        let second = db.upsert_account("http://second.invalid", "reader", None, None, "api_key", "key").unwrap();
        let mut photo: AssetSummary = serde_json::from_value(serde_json::json!({
            "id": "photo", "originalFileName": "photo.jpg", "ownerId": "first-owner"
        })).unwrap();
        for extended in [false, true] {
            db.upsert_assets(&first.id, &[photo.clone()]).unwrap();
            photo.owner_id = None;
            if extended {
                let record = crate::commands::sync::to_enriched_asset_record(photo.clone(), None);
                db.upsert_assets_with_metadata(&second.id, &[record.asset]).unwrap();
            } else {
                db.upsert_assets(&second.id, &[photo.clone()]).unwrap();
            }
            assert!(db.get_asset_summary("photo").unwrap().unwrap().owner_id.is_none());
            db.cache_asset_owner("photo", &first.server_url, "wrong-server-owner").unwrap();
            assert!(db.get_asset_summary("photo").unwrap().unwrap().owner_id.is_none());
            photo.owner_id = Some("first-owner".into());
        }
        cleanup_db(&path);
    }

    #[test]
    fn live_photo_migration_preserves_existing_assets_and_is_idempotent() {
        let path = test_db_path("live-photo-migration");
        let db = Database::test_database(path.clone()).unwrap();
        let photo: AssetSummary = serde_json::from_value(serde_json::json!({
            "id":"existing", "originalFileName":"existing.jpg", "type":"IMAGE"
        })).unwrap();
        db.upsert_assets("account", &[photo]).unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "DROP INDEX idx_assets_live_photo;
             ALTER TABLE assets DROP COLUMN live_photo_video_id;",
        ).unwrap();
        drop(conn);
        drop(db);
        for _ in 0..2 {
            let db = Database::test_database(path.clone()).unwrap();
            let photo = db.get_asset_summary("existing").unwrap().unwrap();
            assert_eq!(photo.original_file_name, "existing.jpg");
            assert!(photo.live_photo_video_id.is_none());
        }
        cleanup_db(&path);
    }

    #[test]
    fn live_photo_link_survives_cache_and_hides_only_its_companion_in_every_grid() {
        let path = test_db_path("live-photo");
        let db = Database::test_database(path.clone()).unwrap();
        let photo: AssetSummary = serde_json::from_value(serde_json::json!({
            "id":"photo", "originalFileName":"photo.jpg", "originalPath":"/photos/photo.jpg",
            "type":"IMAGE", "fileCreatedAt":"2026-10-11T12:00:00Z", "livePhotoVideoId":"motion"
        })).unwrap();
        let video = |id: &str| serde_json::from_value::<AssetSummary>(serde_json::json!({
            "id":id, "originalFileName":format!("{id}.mov"), "originalPath":format!("/photos/{id}.mov"),
            "type":"VIDEO", "fileCreatedAt":"2026-10-11T12:00:01Z"
        })).unwrap();
        db.upsert_assets("account", &[photo.clone(), video("motion"), video("standalone")]).unwrap();
        let foreign: AssetSummary = serde_json::from_value(serde_json::json!({
            "id":"foreign", "originalFileName":"foreign.jpg", "type":"IMAGE",
            "livePhotoVideoId":"standalone"
        })).unwrap();
        db.upsert_assets("another-account", &[foreign]).unwrap();
        let criteria = AssetFilterCriteria { account_id: Some("account".into()), ..Default::default() };
        let assert_pair = |items: Vec<AssetSummary>| {
            assert_eq!(items.len(), 2);
            assert!(!items.iter().any(|asset| asset.id == "motion"));
            assert!(items.iter().any(|asset| asset.id == "standalone"));
            assert_eq!(items.iter().find(|asset| asset.id == "photo").unwrap().live_photo_video_id.as_deref(), Some("motion"));
        };
        assert_pair(db.get_all_assets(None, None, Some(&criteria), None).unwrap());
        let (items, more) = db.get_assets(0, 2, None, None, Some(&criteria), None).unwrap();
        assert_pair(items);
        assert!(!more);
        assert_pair(db.get_all_folder_assets("/photos", Some(&criteria), None, false).unwrap());
        assert_pair(db.get_all_calendar_assets(2026, 10, Some(&criteria), None).unwrap());
        db.replace_album_assets("account", "album", &["photo".into(), "motion".into(), "standalone".into()]).unwrap();
        assert_pair(db.get_all_album_assets("album", Some(&criteria), None).unwrap());
        assert_eq!(db.get_asset_summary("photo").unwrap().unwrap().live_photo_video_id.as_deref(), Some("motion"));
        assert!(db.get_asset_summary("motion").unwrap().is_some());

        let enriched = crate::commands::sync::to_enriched_asset_record(photo.clone(), None);
        db.upsert_assets_with_metadata("account", &[enriched.asset]).unwrap();
        assert_pair(db.get_all_assets(None, None, Some(&criteria), None).unwrap());
        let mut unlinked = photo;
        unlinked.live_photo_video_id = None;
        db.upsert_assets("account", &[unlinked]).unwrap();
        assert_eq!(db.get_all_assets(None, None, Some(&criteria), None).unwrap().len(), 3);
        cleanup_db(&path);
    }

    #[test]
    fn album_membership_filter_splits_assets_in_and_out_of_albums() {
        let path = test_db_path("album-membership");
        let db = Database::test_database(path.clone()).unwrap();
        let assets: Vec<AssetSummary> = ["in-a", "in-b", "loose"].iter().map(|id| serde_json::from_value(serde_json::json!({
            "id":id, "originalFileName":format!("{id}.jpg"), "originalPath":format!("/photos/{id}.jpg"),
            "type":"IMAGE", "fileCreatedAt":"2026-10-11T12:00:00Z"
        })).unwrap()).collect();
        db.upsert_assets("account", &assets).unwrap();
        db.replace_album_assets("account", "album-1", &["in-a".into()]).unwrap();
        db.replace_album_assets("account", "album-2", &["in-a".into(), "in-b".into()]).unwrap();
        let ids = |membership: Option<&str>| {
            let criteria = AssetFilterCriteria { album_membership: membership.map(Into::into), ..Default::default() };
            let mut ids: Vec<String> = db.get_all_assets(None, None, Some(&criteria), None).unwrap()
                .into_iter().map(|asset| asset.id).collect();
            ids.sort();
            let mut folder: Vec<String> = db.get_all_folder_assets("/photos", Some(&criteria), None, false).unwrap()
                .into_iter().map(|asset| asset.id).collect();
            folder.sort();
            assert_eq!(ids, folder);
            ids
        };
        assert_eq!(ids(None), ["in-a", "in-b", "loose"]);
        assert_eq!(ids(Some("in_album")), ["in-a", "in-b"]);
        assert_eq!(ids(Some("not_in_album")), ["loose"]);
        assert_eq!(ids(Some("unknown")), ["in-a", "in-b", "loose"]);
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn complete_people_snapshot_removes_stale_people_and_only_their_account_links() {
        use crate::services::immich_client::PersonSummary;
        let path = test_db_path("people-snapshot");
        let db = Database::test_database(path.clone()).unwrap();
        let person = |id: &str, name: &str| PersonSummary {
            id: id.into(),
            name: Some(name.into()),
            is_hidden: false,
            thumbnail_path: None,
        };
        db.replace_people("account", &[person("stale", "Old"), person("kept", "Kept")]).unwrap();
        db.replace_people("other", &[person("foreign", "Foreign")]).unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "INSERT INTO assets(id,account_id,original_file_name,updated_at,people)
             VALUES('photo','account','photo.jpg',0,'Old, Kept'),
                   ('other-photo','other','other.jpg',0,'Foreign');
             INSERT INTO asset_people(asset_id,person_id,account_id)
             VALUES('photo','stale','account'),('photo','kept','account'),
                   ('other-photo','foreign','other');"
        ).unwrap();
        db.replace_people("account", &[person("kept", "Kept")]).unwrap();
        let ids: Vec<String> = conn.prepare("SELECT id FROM people ORDER BY id").unwrap()
            .query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(ids, ["foreign", "kept"]);
        let names: String = conn.query_row("SELECT people FROM assets WHERE id='photo'", [], |row| row.get(0)).unwrap();
        assert_eq!(names, "Kept");
        let links: i64 = conn.query_row("SELECT COUNT(*) FROM asset_people", [], |row| row.get(0)).unwrap();
        assert_eq!(links, 2);
        db.replace_people("account", &[]).unwrap();
        let links: i64 = conn.query_row("SELECT COUNT(*) FROM asset_people", [], |row| row.get(0)).unwrap();
        assert_eq!(links, 1);
        assert!(db.get_person_account_id("kept").unwrap().is_none());
        assert_eq!(db.get_person_account_id("foreign").unwrap().as_deref(), Some("other"));
        drop(conn);
        drop(db);
        cleanup_db(&path);
    }

    #[test]
    fn menu_migration_accepts_legacy_strings_and_grouped_objects() {
        for (name, raw) in [
            ("legacy-menu", r#"["albums","photos"]"#),
            (
                "grouped-menu",
                r#"[{"key":"albums","group":"library"},{"key":"photos","group":"main"}]"#,
            ),
        ] {
            let path = test_db_path(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings(key, value) VALUES('menu_items', ?1)",
                [raw],
            )
            .unwrap();
            drop(conn);

            let db = Database::test_database(path.clone()).unwrap();
            let migrated: String = db
                .open()
                .unwrap()
                .query_row(
                    "SELECT value FROM settings WHERE key='menu_items'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let preferences: Vec<MenuItemPreference> = serde_json::from_str(&migrated).unwrap();
            assert_eq!(preferences[0].key, "albums");
            assert_eq!(
                preferences[0].group,
                if name == "grouped-menu" {
                    "library"
                } else {
                    "main"
                }
            );
            assert_eq!(preferences[1].key, "photos");
            cleanup_db(&path);
        }
    }

    #[test]
    fn phone_photos_menu_is_added_once_after_folders() {
        let path = test_db_path("phone-photos-menu");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('menu_items', ?1)",
            [r#"["photos","folders","deleted"]"#],
        )
        .unwrap();
        drop(conn);

        let db = Database::test_database(path.clone()).unwrap();
        let read_keys = |db: &Database| -> Vec<String> {
            let raw: String = db
                .open()
                .unwrap()
                .query_row(
                    "SELECT value FROM settings WHERE key='menu_items'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str::<Vec<MenuItemPreference>>(&raw)
                .unwrap()
                .into_iter()
                .map(|item| item.key)
                .collect()
        };
        let keys = read_keys(&db);
        let folders = keys.iter().position(|key| key == "folders").unwrap();
        assert_eq!(keys[folders + 1], "phonePhotos");

        let hidden: Vec<_> = keys.into_iter().filter(|key| key != "phonePhotos").collect();
        db.open()
            .unwrap()
            .execute(
                "UPDATE settings SET value=?1 WHERE key='menu_items'",
                [serde_json::to_string(
                    &hidden
                        .iter()
                        .map(|key| MenuItemPreference {
                            key: key.clone(),
                            group: "main".into(),
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap()],
            )
            .unwrap();
        drop(db);

        let db = Database::test_database(path.clone()).unwrap();
        assert!(!read_keys(&db).contains(&"phonePhotos".to_string()));
        cleanup_db(&path);
    }

    #[test]
    fn phone_photos_settings_round_trip_and_validate_folder_path() {
        let path = test_db_path("phone-photos-settings");
        let db = Database::test_database(path.clone()).unwrap();
        let defaults = db.get_settings().unwrap();
        assert_eq!(defaults.phone_photos_folder_path, "");
        assert!(defaults.phone_photos_info_visible);
        assert_eq!(defaults.phone_photos_info_title, "");
        assert!(defaults
            .menu_items
            .iter()
            .any(|item| item.key == "phonePhotos"));

        let mut next = defaults.clone();
        next.phone_photos_folder_path = " \\mnt\\synology//PhoneBackup/ ".into();
        next.phone_photos_info_visible = false;
        next.phone_photos_info_title = "  Need help?  ".into();
        next.phone_photos_info_description = "Open the app".into();
        let saved = db.update_settings(&next).unwrap();
        assert_eq!(saved.phone_photos_folder_path, "/mnt/synology/PhoneBackup");
        assert!(!saved.phone_photos_info_visible);
        assert_eq!(saved.phone_photos_info_title, "Need help?");
        assert_eq!(saved.phone_photos_info_description, "Open the app");

        let mut invalid = saved.clone();
        invalid.phone_photos_folder_path = "relative/folder".into();
        invalid.live_photo_autoplay = !saved.live_photo_autoplay;
        assert!(db.update_settings(&invalid).is_err());
        let unchanged = db.get_settings().unwrap();
        assert_eq!(unchanged.phone_photos_folder_path, "/mnt/synology/PhoneBackup");
        assert_eq!(unchanged.live_photo_autoplay, saved.live_photo_autoplay);
        cleanup_db(&path);
    }

    #[test]
    fn keyboard_shortcut_overrides_round_trip_and_drop_malformed_entries() {
        let path = test_db_path("keyboard-shortcuts");
        let db = Database::test_database(path.clone()).unwrap();
        let defaults = db.get_settings().unwrap();
        assert!(defaults.keyboard_shortcuts.is_empty());

        let mut next = defaults.clone();
        next.keyboard_shortcuts.insert(
            "photo.favorite".into(),
            vec!["X".into(), " Mod+D ".into(), "X".into()],
        );
        next.keyboard_shortcuts.insert("photo.delete".into(), vec![]);
        next.keyboard_shortcuts
            .insert("photo.share".into(), vec!["".into(), "Mod + S".into()]);
        next.keyboard_shortcuts
            .insert("not a valid id!".into(), vec!["Q".into()]);
        let saved = db.update_settings(&next).unwrap();
        assert_eq!(saved.keyboard_shortcuts.len(), 2);
        assert_eq!(
            saved.keyboard_shortcuts["photo.favorite"],
            vec!["X".to_string(), "Mod+D".to_string()]
        );
        assert!(saved.keyboard_shortcuts["photo.delete"].is_empty());
        assert!(!saved.keyboard_shortcuts.contains_key("photo.share"));

        let reloaded = db.get_settings().unwrap();
        assert_eq!(reloaded.keyboard_shortcuts, saved.keyboard_shortcuts);

        db.open()
            .unwrap()
            .execute(
                "UPDATE settings SET value='not json' WHERE key='keyboard_shortcuts'",
                [],
            )
            .unwrap();
        assert!(db.get_settings().unwrap().keyboard_shortcuts.is_empty());
        cleanup_db(&path);
    }

    #[test]
    fn recent_albums_are_local_ordered_and_limited() {
        let path = test_db_path("recent-albums");
        let db = Database::test_database(path.clone()).unwrap();
        {
            let conn = db.open().unwrap();
            for album_id in ["older", "newer"] {
                conn.execute(
                    "INSERT INTO albums(id, account_id, album_name, owner_id) VALUES(?1, 'account-a', ?1, 'owner')",
                    [album_id],
                ).unwrap();
            }
        }
        db.record_recent_album("older").unwrap();
        db.record_recent_album("newer").unwrap();
        db.open().unwrap().execute(
            "UPDATE recent_albums SET last_used_at='2025-01-01T00:00:00Z' WHERE album_id='older'",
            [],
        ).unwrap();
        db.open().unwrap().execute(
            "UPDATE recent_albums SET last_used_at='2025-01-02T00:00:00Z' WHERE album_id='newer'",
            [],
        ).unwrap();

        let recent = db.get_recent_albums(1).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, "newer");
        cleanup_db(&path);
    }

    #[test]
    fn rename_cached_album_changes_only_the_name() {
        let path = test_db_path("rename-cached-album");
        let db = Database::test_database(path.clone()).unwrap();
        db.open()
            .unwrap()
            .execute(
                "INSERT INTO albums(id, account_id, album_name, owner_id, shared, asset_count)
                 VALUES('album-1', 'account-a', 'Old name', 'owner', 1, 7)",
                [],
            )
            .unwrap();

        db.rename_cached_album("album-1", "New name").unwrap();

        let albums = db.get_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].album_name, "New name");
        assert!(albums[0].shared);
        assert_eq!(albums[0].asset_count, Some(7));
        assert_eq!(albums[0].account_id, "account-a");
        assert!(db.rename_cached_album("missing", "Anything").is_err());
        cleanup_db(&path);
    }

    #[test]
    fn delete_cached_album_clears_cache_rows_and_keeps_assets_and_local_copies() {
        let path = test_db_path("delete-cached-album");
        let db = Database::test_database(path.clone()).unwrap();
        {
            let conn = db.open().unwrap();
            for album_id in ["doomed", "kept"] {
                conn.execute(
                    "INSERT INTO albums(id, account_id, album_name, owner_id) VALUES(?1, 'account-a', ?1, 'owner')",
                    [album_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO album_assets(album_id, asset_id, account_id) VALUES(?1, 'asset-1', 'account-a')",
                    [album_id],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO assets(id, account_id, original_file_name, original_path, updated_at) VALUES('asset-1', 'account-a', 'image.jpg', '/photos/image.jpg', 0)",
                [],
            )
            .unwrap();
        }
        db.record_recent_album("doomed").unwrap();
        db.record_recent_album("kept").unwrap();
        db.upsert_local_saved_asset("asset-1", Some("doomed"), "/saved/doomed/image.jpg", "image.jpg", "album", None, None)
            .unwrap();
        db.upsert_local_saved_asset("asset-1", Some("kept"), "/saved/kept/image.jpg", "image.jpg", "album", None, None)
            .unwrap();

        db.delete_cached_album("doomed").unwrap();

        let remaining: Vec<_> = db.get_albums().unwrap().into_iter().map(|album| album.id).collect();
        assert_eq!(remaining, vec!["kept".to_string()]);
        let recent: Vec<_> = db.get_recent_albums(10).unwrap().into_iter().map(|album| album.id).collect();
        assert_eq!(recent, vec!["kept".to_string()]);
        let conn = db.open().unwrap();
        let membership: Vec<String> = conn
            .prepare("SELECT album_id FROM album_assets ORDER BY album_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(membership, vec!["kept".to_string()]);
        let recent_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM recent_albums WHERE album_id = 'doomed'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(recent_rows, 0);
        let asset_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM assets WHERE id = 'asset-1'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(asset_rows, 1);
        drop(conn);

        let saved = db.list_local_saved_assets().unwrap();
        let doomed_copy = saved.iter().find(|copy| copy.local_path == "/saved/doomed/image.jpg").unwrap();
        assert_eq!(doomed_copy.album_id, None);
        let kept_copy = saved.iter().find(|copy| copy.local_path == "/saved/kept/image.jpg").unwrap();
        assert_eq!(kept_copy.album_id.as_deref(), Some("kept"));
        cleanup_db(&path);
    }

    fn server_album(id: &str, name: &str) -> crate::services::immich_client::AlbumSummary {
        crate::services::immich_client::AlbumSummary {
            id: id.to_string(),
            album_name: name.to_string(),
            album_thumbnail_asset_id: None,
            owner_id: "owner".to_string(),
            shared: false,
            created_at: None,
            updated_at: None,
            start_date: None,
            end_date: None,
            asset_count: Some(1),
            owner: None,
            description: None,
            saved_local_folder_path: None,
            role: None,
            is_read_only: None,
        }
    }

    #[test]
    fn replace_albums_prunes_albums_missing_from_the_accounts_server_list() {
        let path = test_db_path("replace-albums");
        let db = Database::test_database(path.clone()).unwrap();
        db.upsert_albums(
            "account-a",
            &[server_album("kept", "Kept"), server_album("deleted", "Deleted")],
        )
        .unwrap();
        db.upsert_albums("account-b", &[server_album("other-account", "Other")])
            .unwrap();
        {
            let conn = db.open().unwrap();
            conn.execute(
                "INSERT INTO assets(id, account_id, original_file_name, original_path, updated_at) VALUES('asset-1', 'account-a', 'image.jpg', '/photos/image.jpg', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO album_assets(album_id, asset_id, account_id) VALUES('deleted', 'asset-1', 'account-a')",
                [],
            )
            .unwrap();
        }
        db.record_recent_album("deleted").unwrap();
        db.upsert_local_saved_asset("asset-1", Some("deleted"), "/saved/deleted/image.jpg", "image.jpg", "album", None, None)
            .unwrap();

        let removed = db
            .replace_albums(
                "account-a",
                &[server_album("kept", "Kept renamed"), server_album("new", "New")],
            )
            .unwrap();

        assert_eq!(removed, vec!["deleted".to_string()]);
        let mut albums: Vec<_> = db
            .get_albums()
            .unwrap()
            .into_iter()
            .map(|album| (album.id, album.album_name, album.account_id))
            .collect();
        albums.sort();
        assert_eq!(
            albums,
            vec![
                ("kept".into(), "Kept renamed".into(), "account-a".into()),
                ("new".into(), "New".into(), "account-a".into()),
                ("other-account".into(), "Other".into(), "account-b".into()),
            ]
        );
        assert!(db.get_recent_albums(10).unwrap().is_empty());
        let conn = db.open().unwrap();
        let membership: i64 = conn
            .query_row("SELECT COUNT(*) FROM album_assets WHERE album_id = 'deleted'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(membership, 0);
        let asset_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM assets WHERE id = 'asset-1'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(asset_rows, 1);
        drop(conn);
        let saved = db.list_local_saved_assets().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].album_id, None);

        assert_eq!(db.replace_albums("account-a", &[]).unwrap().len(), 2);
        let remaining: Vec<_> = db.get_albums().unwrap().into_iter().map(|album| album.id).collect();
        assert_eq!(remaining, vec!["other-account".to_string()]);
        cleanup_db(&path);
    }

    #[test]
    fn folders_base_directory_is_account_scoped_and_validated_against_cached_files() {
        let path = test_db_path("folders-base");
        let db = Database::test_database(path.clone()).unwrap();
        db.open().unwrap().execute(
            "INSERT INTO assets(id, account_id, original_file_name, original_path, updated_at) VALUES('asset-1', 'account-a', 'image.jpg', '/photos/2024/image.jpg', 0)",
            [],
        ).unwrap();

        assert_eq!(db.get_folders_base_directory("account-a").unwrap(), "");
        assert_eq!(
            db.set_folders_base_directory("account-a", "/photos/2024/")
                .unwrap(),
            "/photos/2024"
        );
        assert_eq!(
            db.get_folders_base_directory("account-a").unwrap(),
            "/photos/2024"
        );
        assert_eq!(db.get_folders_base_directory("account-b").unwrap(), "");
        assert!(db
            .set_folders_base_directory("account-a", "/missing")
            .is_err());
        assert!(db
            .set_folders_base_directory("account-b", "/photos/2024")
            .is_err());
        for invalid in [
            "photos/2024",
            "/photos/../2024",
            "/photos/./2024",
            "/photos/\0",
        ] {
            assert!(db.set_folders_base_directory("account-a", invalid).is_err());
            assert_eq!(
                db.get_folders_base_directory("account-a").unwrap(),
                "/photos/2024"
            );
        }
        assert_eq!(
            db.set_folders_base_directory("account-a", " /photos//2024/// ")
                .unwrap(),
            "/photos/2024"
        );
        assert_eq!(
            db.set_folders_base_directory("account-a", "/photos")
                .unwrap(),
            "/photos"
        );
        assert!(db
            .set_folders_base_directory("account-a", "/photos/202")
            .is_err());
        assert_eq!(db.set_folders_base_directory("account-a", "/").unwrap(), "");
        assert_eq!(db.set_folders_base_directory("account-a", "").unwrap(), "");
        cleanup_db(&path);
    }

    #[test]
    fn folder_paths_support_windows_unicode_and_literal_sql_wildcards() {
        let path = test_db_path("folders-paths");
        let db = Database::test_database(path.clone()).unwrap();
        for (id, original_path) in [
            ("windows", r"C:\photos\été_100%\image.jpg"),
            ("other", r"C:\photos\étéX100Y\other.jpg"),
            ("root", "/root.jpg"),
        ] {
            db.open().unwrap().execute(
                "INSERT INTO assets(id, account_id, original_file_name, original_path, updated_at) VALUES(?1, 'account-a', 'image.jpg', ?2, 0)",
                params![id, original_path],
            ).unwrap();
        }
        assert_eq!(
            db.set_folders_base_directory("account-a", r" C:\photos\été_100%\ ")
                .unwrap(),
            "C:/photos/été_100%"
        );
        let dirs = db.get_unique_original_paths().unwrap();
        assert!(dirs.contains(&"C:/photos/été_100%".to_string()));
        assert!(dirs.contains(&"/".to_string()));
        let (assets, _) = db
            .get_folder_assets("C:/photos/été_100%", 0, 40, None, None, false)
            .unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].id, "windows");
        let layout_assets = db
            .get_all_folder_assets("C:/photos/été_100%", None, None, false)
            .unwrap();
        assert_eq!(layout_assets.len(), 1);
        assert_eq!(layout_assets[0].id, "windows");
        assert_eq!(
            db.set_folders_base_directory("account-a", "C:/").unwrap(),
            "C:"
        );
        cleanup_db(&path);
    }

    #[test]
    fn recursive_folder_queries_include_all_descendants_only() {
        let path = test_db_path("folders-recursive");
        let db = Database::test_database(path.clone()).unwrap();
        for (id, original_path) in [
            ("direct", "/nas/Phone/direct.jpg"),
            ("nested", "/nas/Phone/iPhone/2026/09/nested.jpg"),
            ("windows", r"\nas\Phone\Android\win.jpg"),
            ("sibling", "/nas/Phone 2/sibling.jpg"),
            ("prefix", "/nas/Phones/prefix.jpg"),
            ("root", "/root.jpg"),
        ] {
            db.open().unwrap().execute(
                "INSERT INTO assets(id, account_id, original_file_name, original_path, updated_at) VALUES(?1, 'account-a', 'image.jpg', ?2, 0)",
                params![id, original_path],
            ).unwrap();
        }
        let sorted_ids = |mut ids: Vec<String>| {
            ids.sort();
            ids
        };

        let (paged, has_more) = db
            .get_folder_assets("/nas/Phone", 0, 40, None, None, true)
            .unwrap();
        assert!(!has_more);
        let expected = vec!["direct", "nested", "windows"];
        assert_eq!(
            sorted_ids(paged.into_iter().map(|asset| asset.id).collect()),
            expected
        );
        let all = db
            .get_all_folder_assets("/nas/Phone", None, None, true)
            .unwrap();
        assert_eq!(
            sorted_ids(all.into_iter().map(|asset| asset.id).collect()),
            expected
        );

        let (direct_only, _) = db
            .get_folder_assets("/nas/Phone", 0, 40, None, None, false)
            .unwrap();
        assert_eq!(
            direct_only
                .into_iter()
                .map(|asset| asset.id)
                .collect::<Vec<_>>(),
            vec!["direct"]
        );

        let (scope_sql, scope_params) = scope_asset_ids_query(&ViewScope {
            kind: "folder".into(),
            path: Some("/nas/Phone".into()),
            recursive: Some(true),
            ..Default::default()
        });
        let conn = db.open().unwrap();
        let mut stmt = conn.prepare(&scope_sql).unwrap();
        let scoped = stmt
            .query_map(params_from_iter(scope_params.iter()), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(sorted_ids(scoped), expected);

        let root_all = db.get_all_folder_assets("/", None, None, true).unwrap();
        assert_eq!(root_all.len(), 6);
        cleanup_db(&path);
    }
}
