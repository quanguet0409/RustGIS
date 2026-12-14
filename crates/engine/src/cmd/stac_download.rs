//! `stac.download`: one asset of each of several STAC items, saved to a folder (#4543). It runs as
//! an export: off the window, with progress by file and Cancel between files. A file already being
//! received runs to its end, and only one is held in memory at a time.

use serde_json::Value;

use super::exports::Work;
use crate::{CommandSpec as C, Session};

pub fn commands() -> Vec<C> {
    vec![
        C::new("stac.download", "Download STAC Assets", "Home › Add › Web Data › STAC Search", |s, p| super::exports::write_here(s, p, "stac.download"))
            .roles(&[])
            .effects(crate::policy::Effects::NONE.with(crate::policy::Effect::Network).with(crate::policy::Effect::Files))
            .export("Download STAC Assets", download_work)
            .params(
                r#"{"items": [STAC items as stac.search returns them, or {"url": an item's address}, each with its own "asset"?: key], "asset"?: key for those without one (default: each item's, as stac.addAsset picks it), "folder": where the files are saved (made when missing; a file already there under the same name is kept and not fetched again), "anonymous"?: bool (read without any saved login or implicit credentials)}"#,
            ),
    ]
}

#[cfg(target_arch = "wasm32")]
fn download_work(_: &Session, _: &Value) -> Result<Work, String> {
    Err("Downloading STAC assets to a folder is on the desktop".into())
}

#[cfg(not(target_arch = "wasm32"))]
use desktop::download_work;

#[cfg(not(target_arch = "wasm32"))]
mod desktop {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use rustgis_data::loss::{LossCode, Note, Notes};
    use serde_json::json;

    use super::super::exports::Wrote;
    use super::*;
    use crate::cmd::{b, ps};
    use crate::render::rustgis_tiles::address::Reach;
    use crate::render::rustgis_tiles::{cache, stac};

    /// The most items one download takes.
    const MAX_ITEMS: usize = 500;
    /// How long one file may take.
    const FILE_WAIT: Duration = Duration::from_secs(1800);
    /// The failed files a notice names, the rest counted.
    const NAMED: usize = 3;
    /// The longest file name made.
    const MAX_NAME: usize = 150;

    pub(super) fn download_work(s: &Session, p: &Value) -> Result<Work, String> {
        let items =
            p.get("items").and_then(Value::as_array).filter(|a| !a.is_empty()).ok_or("give items (STAC items, or their addresses)")?;
        if items.len() > MAX_ITEMS {
            return Err(format!("{} items are more than one download takes ({MAX_ITEMS}): narrow the choice", items.len()));
        }
        let folder = ps(p, "folder").map(str::trim).filter(|f| !f.is_empty()).ok_or("give folder (where the files are saved)")?;
        let folder = PathBuf::from(folder);
        let asset = ps(p, "asset").map(str::to_string);
        let anonymous = s.web_logins.is_anonymous() || b(p, "anonymous") == Some(true);
        let items = items.clone();
        Ok(Box::new(move || download(&items, asset.as_deref(), &folder, anonymous)))
    }

    /// The files and folder one run made, taken away again unless it finishes: a cancelled export
    /// leaves nothing behind.
    #[derive(Default)]
    struct Made {
        files: Vec<PathBuf>,
        folder: Option<PathBuf>,
    }

    impl Drop for Made {
        fn drop(&mut self) {
            for file in &self.files {
                let _ = std::fs::remove_file(file);
            }
            // Only an empty folder is removed.
            if let Some(folder) = &self.folder {
                let _ = std::fs::remove_dir(folder);
            }
        }
    }

    fn download(items: &[Value], asset: Option<&str>, folder: &Path, anonymous: bool) -> Result<Wrote, String> {
        rustgis_data::progress::begin(items.len());
        rustgis_data::progress::check().map_err(|e| e.to_string())?;
        let mut made = Made::default();
        made.folder = (!folder.exists()).then(|| folder.to_path_buf());
        std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let (mut files, mut failed) = (Vec::new(), Vec::new());
        let mut reused = 0usize;
        for (n, given) in items.iter().enumerate() {
            rustgis_data::progress::check().map_err(|e| e.to_string())?;
            match one(given, asset, folder, anonymous) {
                Ok((path, had)) => {
                    if had {
                        reused += 1;
                    } else {
                        made.files.push(path.clone());
                    }
                    files.push(path.display().to_string());
                }
                Err((name, why)) => failed.push(format!("{}: {why}", name.unwrap_or_else(|| format!("item {}", n + 1)))),
            }
            rustgis_data::progress::step(1).map_err(|e| e.to_string())?;
        }
        if files.is_empty() {
            return Err(format!("nothing was downloaded: {}", named(&failed)));
        }
        let downloaded = files.len() - reused;
        // Finished: what it made stays.
        made.files.clear();
        made.folder = None;
        let mut notes = Notes::new();
        if reused > 0 {
            notes.push(Note::plain(format!(
                "{reused} file(s) were already in {} under the same name: kept, not fetched again",
                folder.display()
            )));
        }
        if !failed.is_empty() {
            notes.push(Note::loss(
                LossCode::DroppedFeature,
                format!("{} of {} items were not downloaded: {}", failed.len(), items.len(), named(&failed)),
            ));
        }
        notes.push(Note::plain(format!("{downloaded} file(s) downloaded to {}", folder.display())));
        let answer = json!({"folder": folder.display().to_string(), "files": files, "downloaded": downloaded, "reused": reused, "failed": failed.len()});
        Ok(Wrote {
            answer,
            notes,
            diagnostics: Vec::new(),
            refused_notes: Vec::new(),
            written_path: Some(folder.display().to_string()),
            download: None,
            then: None,
            owner: None,
            crs_used: Vec::new(),
            crs_converted: Vec::new(),
        })
    }

    fn named(failed: &[String]) -> String {
        let mut text = failed.iter().take(NAMED).cloned().collect::<Vec<_>>().join("; ");
        if failed.len() > NAMED {
            text.push_str(&format!("; and {} more", failed.len() - NAMED));
        }
        text
    }

    /// Saves one item's asset, saying where it is and whether it was there already; a failure
    /// gives the item's id when it was read.
    fn one(given: &Value, asset: Option<&str>, folder: &Path, anonymous: bool) -> Result<(PathBuf, bool), (Option<String>, String)> {
        // An item given whole is read as `stac.addAsset` reads one: its assets may only be public.
        let wrapped = if given.get("url").is_some() && given.get("assets").is_none() { given.clone() } else { json!({"item": given}) };
        let item = crate::cmd::stac::item(&wrapped, anonymous).map_err(|e| (None, e))?;
        let fail = |e: String| (Some(item.id.clone()), e);
        // An item may name its own asset, as the STAC Search pane's choice on each card does.
        let (key, href) = item.asset_href(given.get("asset").and_then(Value::as_str).or(asset)).map_err(fail)?;
        if !(href.starts_with("https://") || href.starts_with("http://")) {
            return Err(fail(format!("its {key} asset is not at a web address")));
        }
        let media = item.pick(Some(&key)).map(|a| a.media_type.clone()).unwrap_or_default();
        let path = folder.join(file_name(&item.id, &href, &media));
        if path.is_file() {
            return Ok((path, true));
        }
        let signed = stac::sign_blocking(&href, item.signs_with_planetary_computer()).map_err(fail)?;
        let url = crate::service_logins::fetch_url(anonymous, &signed);
        let ceiling = if item.origin_reach == Reach::Public { Reach::Public } else { cache::ceiling_for(&url) };
        let bytes = cache::download_blocking_with_origin_within(&url, cache::MAX_DOWNLOAD, FILE_WAIT, &[], ceiling).map_err(fail)?.bytes;
        rustgis_data::io::write_atomic(&path, &bytes).map_err(|e| fail(e.to_string()))?;
        Ok((path, false))
    }

    /// A file name for an item's asset, from text that is hostile: the address's last part, with
    /// the item's id in front unless it already holds it, so that two items' `B04.tif` differ and
    /// a later download doesn't take one for the other.
    pub(super) fn file_name(id: &str, href: &str, media: &str) -> String {
        let address = href.split(['?', '#']).next().unwrap_or_default();
        let last = clean(address.rsplit('/').next().unwrap_or_default());
        let id = clean(id);
        let stem = last.rsplit_once('.').map_or(last.as_str(), |(s, _)| s);
        let extension = match last.rsplit_once('.') {
            Some((_, e)) if !e.is_empty() && e.len() <= 8 => e.to_string(),
            _ if media.contains("tiff") => "tif".into(),
            _ if media.contains("las") => "laz".into(),
            _ => "dat".into(),
        };
        let whole = if !id.is_empty() && !stem.contains(&id) { format!("{id}_{stem}") } else { stem.to_string() };
        // The end tells items of one collection apart, so it is what is kept of a long name.
        let skip = whole.chars().count().saturating_sub(MAX_NAME);
        let whole: String = whole.chars().skip(skip).collect();
        let whole = whole.trim_matches(['.', '_']);
        let whole = if whole.is_empty() { "asset" } else { whole };
        let device = whole.split('.').next().unwrap_or_default().to_ascii_uppercase();
        let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (device.len() == 4
                && (device.starts_with("COM") || device.starts_with("LPT"))
                && device.ends_with(|c: char| c.is_ascii_digit()));
        format!("{}{whole}.{extension}", if reserved { "_" } else { "" })
    }

    /// Letters, digits, `.`, `-` and `_`; anything else (a separator, a drive's colon) is `_`.
    fn clean(text: &str) -> String {
        text.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn names_stay_inside_the_folder_and_tell_items_apart() {
            assert_eq!(file_name("T1", "https://x.org/a/B04.tif?sig=1", ""), "T1_B04.tif");
            assert_eq!(file_name("N123E456", "https://x.org/N123E456_dem.tif", ""), "N123E456_dem.tif");
            assert_eq!(file_name("../..", "https://x.org/..", "image/tiff; application=geotiff"), "asset.tif");
            assert_eq!(file_name("con", "https://x.org/con", ""), "_con.dat");
            let long = file_name(&"a".repeat(500), "https://x.org/b.tif", "");
            assert_eq!(long.len(), MAX_NAME + 4);
            assert!(long.ends_with("_b.tif"), "{long}");
            for name in [file_name("a\\b:c", "https://x.org/%2e%2e%5cq.tif", ""), file_name("", "", "")] {
                assert!(!name.contains(['/', '\\', ':']), "{name}");
            }
        }
    }
}
