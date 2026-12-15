//! What the window tells people (toasts, the banner, empty pages, dialog texts), worked out
//! here without GTK so it can be tested.

use crate::arm::{ArmError, Container, PublicAccess, Rights, StorageAccount};
use crate::auth::first_line;
use crate::model::Tier;

/// What the button on a toast about finished uploads does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastButton {
    None,
    /// Opens the one link that was copied.
    Open,
    /// Shows the failed uploads.
    Show,
}

/// The one toast when a batch of uploads ends: what was copied and what failed. None when
/// there is nothing to say. Short, so it fits beside its button in a 360 px window.
pub fn batch_toast(links: usize, failed: usize) -> Option<(String, ToastButton)> {
    let copied = match links {
        0 => None,
        1 => Some("Link copied"),
        _ => Some("Links copied"),
    };
    match (copied, failed) {
        (None, 0) => None,
        (None, 1) => Some(("1 upload failed".into(), ToastButton::Show)),
        (None, n) => Some((format!("{n} uploads failed"), ToastButton::Show)),
        (Some(c), 0) if links == 1 => Some((c.into(), ToastButton::Open)),
        (Some(c), 0) => Some((format!("{c}, one per line"), ToastButton::None)),
        (Some(c), n) => Some((format!("{c} · {n} failed"), ToastButton::Show)),
    }
}

/// Toast for dropped or picked items that were not uploaded (folders, unreadable files).
pub fn skipped_toast(n: usize) -> String {
    if n == 1 {
        "1 item skipped: not a file".into()
    } else {
        format!("{n} items skipped: not files")
    }
}

/// Why uploads are paused. Shown in the banner; a drop or a retry while paused says the
/// short version in a toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pause {
    NoAccount,
    NoUploadContainer,
    AnonymousOff,
    /// The upload container is not set to Blob access.
    NotBlob(String),
    /// Storage Blob Data Contributor is missing.
    NoDataRole,
    /// A check could not run.
    Unchecked {
        what: &'static str,
        error: String,
    },
}

impl Pause {
    /// The banner's text.
    pub fn banner(&self) -> String {
        let reason = match self {
            Pause::NoAccount => return "Choose a storage account in Preferences".into(),
            Pause::NoUploadContainer => "no upload container is chosen".to_string(),
            Pause::AnonymousOff => "anonymous access is off on this storage account".to_string(),
            Pause::NotBlob(c) => format!("{c} is not set to Blob access"),
            Pause::NoDataRole => "you don't have Storage Blob Data Contributor".to_string(),
            Pause::Unchecked { what, error } => {
                format!("couldn't read {what} ({})", first_line(error))
            }
        };
        format!("Uploads are paused: {reason}")
    }

    /// The same reason, short enough for a toast.
    pub fn toast(&self) -> &'static str {
        match self {
            Pause::NoAccount => "Choose a storage account first",
            Pause::NoUploadContainer => "Choose an upload container first",
            Pause::AnonymousOff => "Paused: anonymous access is off",
            Pause::NotBlob(_) => "Paused: not set to Blob access",
            Pause::NoDataRole => "Paused: missing the data role",
            Pause::Unchecked { .. } => "Paused: setup check failed",
        }
    }
}

/// The three checks of the setup: why uploads are paused, or None when they can run.
pub fn check_setup(
    account_id: &str,
    upload: Option<&str>,
    accounts: &Result<Vec<StorageAccount>, ArmError>,
    containers: &Result<Vec<Container>, ArmError>,
    rights: &Result<Rights, ArmError>,
) -> Option<Pause> {
    let unchecked = |what, e: &ArmError| {
        Some(Pause::Unchecked {
            what,
            error: e.to_string(),
        })
    };
    let (accounts, containers, rights) = match (accounts, containers, rights) {
        (Err(e), _, _) => return unchecked("the storage account", e),
        (_, Err(e), _) => return unchecked("the containers", e),
        (_, _, Err(e)) => return unchecked("your permissions", e),
        (Ok(a), Ok(c), Ok(r)) => (a, c, r),
    };
    if !accounts
        .iter()
        .any(|a| a.id.eq_ignore_ascii_case(account_id) && a.allow_blob_public_access)
    {
        return Some(Pause::AnonymousOff);
    }
    let Some(up) = upload else {
        return Some(Pause::NoUploadContainer);
    };
    if !containers
        .iter()
        .any(|c| c.name == up && c.public_access == PublicAccess::Blob)
    {
        return Some(Pause::NotBlob(up.to_string()));
    }
    if !rights.read_write_delete_blobs {
        return Some(Pause::NoDataRole);
    }
    None
}

/// An empty page in place of the files or the transfers. Plain text (not markup).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Empty {
    pub icon: &'static str,
    pub title: &'static str,
    pub description: String,
}

/// The page shown instead of the files when none are listed.
pub struct FilesPage<'a> {
    /// The text in the search entry.
    pub query: &'a str,
    /// The shown container has files; the search hides all of them.
    pub has_files: bool,
    /// Its files (or the account's containers) are being listed.
    pub loading: bool,
    pub account_chosen: bool,
    /// The account's containers were listed.
    pub containers_known: bool,
    pub current: Option<&'a str>,
    pub upload: Option<&'a str>,
    pub paused: bool,
}

pub fn files_empty(page: &FilesPage) -> Empty {
    let empty = |icon, title, description: String| Empty {
        icon,
        title,
        description,
    };
    let query = page.query.trim();
    if page.has_files && !query.is_empty() {
        return empty(
            "system-search-symbolic",
            "No Results",
            format!("No files match “{query}”"),
        );
    }
    if page.loading {
        return empty("", "Loading…", String::new());
    }
    let Some(current) = page.current else {
        return match (page.account_chosen, page.containers_known) {
            (false, _) => empty(
                "folder-symbolic",
                "No Container",
                "Choose a storage account in Preferences".into(),
            ),
            (true, true) => empty(
                "folder-symbolic",
                "No Container",
                "Create one with the + button in the sidebar".into(),
            ),
            (true, false) => empty(
                "dialog-warning-symbolic",
                "Containers Not Loaded",
                "Choose Refresh in the main menu to try again".into(),
            ),
        };
    };
    match page.upload {
        Some(up) if !page.paused && up == current => empty(
            "document-send-symbolic",
            "Drop Files Here",
            "Each file gets a public link".into(),
        ),
        Some(up) if !page.paused => empty(
            "folder-symbolic",
            "No Files",
            format!("Files you drop here upload to {up}"),
        ),
        _ => empty("folder-symbolic", "No Files", "Uploads are paused".into()),
    }
}

/// The empty Uploading or Failed page.
pub fn transfers_empty(failed: bool) -> Empty {
    if failed {
        Empty {
            icon: "emblem-ok-symbolic",
            title: "No Failed Uploads",
            description: String::new(),
        }
    } else {
        Empty {
            icon: "document-send-symbolic",
            title: "No Uploads",
            description: String::new(),
        }
    }
}

/// The tier every file has, or None when they differ (or there are no files).
pub fn common_tier(tiers: &[Tier]) -> Option<Tier> {
    let first = *tiers.first()?;
    tiers.iter().all(|t| *t == first).then_some(first)
}

/// The Delete Container question: what goes away, and which uploads it stops.
pub fn delete_container_text(
    name: &str,
    files: Option<usize>,
    running: usize,
    queued: usize,
) -> String {
    let body = match files {
        Some(0) => format!("This deletes {name}. It has no files."),
        Some(1) => format!("This deletes {name} and its 1 file. Every link to it stops working."),
        Some(n) => {
            format!("This deletes {name} and its {n} files. Every link to them stops working.")
        }
        None => {
            format!("This deletes {name} and every file in it. Every link to them stops working.")
        }
    };
    let uploads = match (running, queued) {
        (0, 0) => return body,
        (1, 0) => "1 upload to it is running and will be cancelled.".to_string(),
        (n, 0) => format!("{n} uploads to it are running and will be cancelled."),
        (0, 1) => "1 upload to it is queued and will be cancelled.".to_string(),
        (0, n) => format!("{n} uploads to it are queued and will be cancelled."),
        (r, q) => format!("{r} running and {q} queued uploads to it will be cancelled."),
    };
    format!("{body}\n\n{uploads}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// About what fits a toast at 360 px (Adwaita Sans 11): 266 px alone, about 175 px
    /// beside a button.
    const PLAIN: usize = 34;
    const WITH_BUTTON: usize = 24;

    #[test]
    fn batch_toast_covers_links_and_failures() {
        assert_eq!(batch_toast(0, 0), None);
        assert_eq!(
            batch_toast(1, 0),
            Some(("Link copied".into(), ToastButton::Open))
        );
        assert_eq!(
            batch_toast(3, 0),
            Some(("Links copied, one per line".into(), ToastButton::None))
        );
        assert_eq!(
            batch_toast(0, 1),
            Some(("1 upload failed".into(), ToastButton::Show))
        );
        assert_eq!(
            batch_toast(0, 3),
            Some(("3 uploads failed".into(), ToastButton::Show))
        );
        assert_eq!(
            batch_toast(1, 2),
            Some(("Link copied · 2 failed".into(), ToastButton::Show))
        );
        assert_eq!(
            batch_toast(4, 1),
            Some(("Links copied · 1 failed".into(), ToastButton::Show))
        );
    }

    #[test]
    fn toasts_are_short_enough_for_a_narrow_window() {
        for (links, failed) in [(1, 0), (0, 1), (0, 99), (1, 99), (99, 99)] {
            let (text, button) = batch_toast(links, failed).unwrap();
            let max = if button == ToastButton::None {
                PLAIN
            } else {
                WITH_BUTTON
            };
            assert!(text.chars().count() <= max, "{text}");
        }
        for n in [1, 2, 999] {
            assert!(skipped_toast(n).chars().count() <= PLAIN);
        }
        for p in [
            Pause::NoAccount,
            Pause::NoUploadContainer,
            Pause::AnonymousOff,
            Pause::NotBlob("c".into()),
            Pause::NoDataRole,
            Pause::Unchecked {
                what: "x",
                error: "y".into(),
            },
        ] {
            assert!(p.toast().chars().count() <= PLAIN, "{}", p.toast());
        }
    }

    #[test]
    fn skipped_items_count() {
        assert_eq!(skipped_toast(1), "1 item skipped: not a file");
        assert_eq!(skipped_toast(3), "3 items skipped: not files");
    }

    const ACCOUNT: &str = "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/exampleacct";

    fn account(public: bool) -> StorageAccount {
        StorageAccount {
            // ARM ids are compared without case.
            id: ACCOUNT.replace("resourceGroups", "resourcegroups"),
            name: "exampleacct".into(),
            location: "westus2".into(),
            kind: "StorageV2".into(),
            resource_group: "rg".into(),
            allow_blob_public_access: public,
        }
    }

    fn container(name: &str, access: PublicAccess) -> Container {
        Container {
            name: name.into(),
            public_access: access,
        }
    }

    fn rights(data: bool) -> Rights {
        Rights {
            read_write_delete_blobs: data,
            ..Rights::default()
        }
    }

    #[test]
    fn setup_checks_in_order() {
        let ok = || Ok(vec![account(true)]);
        let blob = || Ok(vec![container("files", PublicAccess::Blob)]);
        let all = || Ok(rights(true));
        let check = |a: &Result<Vec<StorageAccount>, ArmError>,
                     c: &Result<Vec<Container>, ArmError>,
                     r: &Result<Rights, ArmError>,
                     up: Option<&str>| check_setup(ACCOUNT, up, a, c, r);

        assert_eq!(check(&ok(), &blob(), &all(), Some("files")), None);
        assert_eq!(
            check(&Ok(vec![account(false)]), &blob(), &all(), Some("files")),
            Some(Pause::AnonymousOff)
        );
        assert_eq!(
            check(&Ok(vec![]), &blob(), &all(), Some("files")),
            Some(Pause::AnonymousOff)
        );
        assert_eq!(
            check(&ok(), &blob(), &all(), None),
            Some(Pause::NoUploadContainer)
        );
        // Listable is not Blob access: the list of files would be public.
        let listable = Ok(vec![container("files", PublicAccess::Container)]);
        assert_eq!(
            check(&ok(), &listable, &all(), Some("files")),
            Some(Pause::NotBlob("files".into()))
        );
        assert_eq!(
            check(&ok(), &blob(), &all(), Some("gone")),
            Some(Pause::NotBlob("gone".into()))
        );
        assert_eq!(
            check(&ok(), &blob(), &Ok(rights(false)), Some("files")),
            Some(Pause::NoDataRole)
        );
        // Unreadable checks come first, the account before the rest.
        let err = || ArmError::Unexpected("no id\nmore".into());
        assert_eq!(
            check(&Err(err()), &Err(err()), &Err(err()), None),
            Some(Pause::Unchecked {
                what: "the storage account",
                error: err().to_string()
            })
        );
        assert_eq!(
            check(&ok(), &Err(err()), &Err(err()), None),
            Some(Pause::Unchecked {
                what: "the containers",
                error: err().to_string()
            })
        );
        assert_eq!(
            check(&ok(), &blob(), &Err(err()), None),
            Some(Pause::Unchecked {
                what: "your permissions",
                error: err().to_string()
            })
        );
    }

    #[test]
    fn banner_texts() {
        assert_eq!(
            Pause::NoAccount.banner(),
            "Choose a storage account in Preferences"
        );
        assert_eq!(
            Pause::NotBlob("files".into()).banner(),
            "Uploads are paused: files is not set to Blob access"
        );
        // Only the first line of an error, so the banner stays one sentence.
        assert_eq!(
            Pause::Unchecked {
                what: "the containers",
                error: "Azure returned 500: x\nTrace ID: 1".into()
            }
            .banner(),
            "Uploads are paused: couldn't read the containers (Azure returned 500: x)"
        );
    }

    fn page<'a>(current: Option<&'a str>, upload: Option<&'a str>, paused: bool) -> FilesPage<'a> {
        FilesPage {
            query: "",
            has_files: false,
            loading: false,
            account_chosen: true,
            containers_known: true,
            current,
            upload,
            paused,
        }
    }

    #[test]
    fn empty_pages_say_where_files_go() {
        let up = files_empty(&page(Some("files"), Some("files"), false));
        assert_eq!(up.title, "Drop Files Here");
        assert_eq!(up.description, "Each file gets a public link");
        let other = files_empty(&page(Some("docs"), Some("files"), false));
        assert_eq!(other.title, "No Files");
        assert_eq!(other.description, "Files you drop here upload to files");
        // Paused, with or without an upload container: never promise a link.
        for p in [
            page(Some("files"), Some("files"), true),
            page(Some("docs"), None, true),
            page(Some("docs"), None, false),
        ] {
            let e = files_empty(&p);
            assert_eq!(e.title, "No Files");
            assert_eq!(e.description, "Uploads are paused");
        }
        assert_eq!(files_empty(&page(None, None, true)).title, "No Container");
        // A failed listing is not an account without containers.
        assert_eq!(
            files_empty(&FilesPage {
                containers_known: false,
                ..page(None, None, false)
            })
            .title,
            "Containers Not Loaded"
        );
        // Nothing is known yet: no claim about files or containers.
        assert_eq!(
            files_empty(&FilesPage {
                loading: true,
                ..page(None, None, false)
            })
            .title,
            "Loading…"
        );
        assert_eq!(
            files_empty(&FilesPage {
                account_chosen: false,
                ..page(None, None, true)
            })
            .description,
            "Choose a storage account in Preferences"
        );
    }

    #[test]
    fn a_search_without_matches_is_not_an_empty_container() {
        let search = |has_files| {
            files_empty(&FilesPage {
                query: " a<b> ",
                has_files,
                ..page(Some("files"), Some("files"), false)
            })
        };
        let none = search(true);
        assert_eq!(none.title, "No Results");
        // Plain text: the window escapes it.
        assert_eq!(none.description, "No files match “a<b>”");
        // Nothing to search in: the container's own empty page.
        assert_eq!(search(false).title, "Drop Files Here");
    }

    #[test]
    fn transfer_pages_name_what_is_missing() {
        assert_eq!(transfers_empty(false).title, "No Uploads");
        assert_eq!(transfers_empty(true).title, "No Failed Uploads");
    }

    #[test]
    fn common_tier_only_when_all_agree() {
        assert_eq!(common_tier(&[]), None);
        assert_eq!(common_tier(&[Tier::Cool]), Some(Tier::Cool));
        assert_eq!(common_tier(&[Tier::Cool, Tier::Cool]), Some(Tier::Cool));
        assert_eq!(common_tier(&[Tier::Cool, Tier::Hot]), None);
    }

    #[test]
    fn delete_container_names_the_uploads_it_stops() {
        let t = |files, r, q| delete_container_text("files", files, r, q);
        assert_eq!(t(Some(0), 0, 0), "This deletes files. It has no files.");
        assert!(t(Some(2), 0, 0).contains("its 2 files"));
        assert!(t(None, 0, 0).contains("every file in it"));
        assert!(t(Some(1), 1, 0).ends_with("\n\n1 upload to it is running and will be cancelled."));
        assert!(t(Some(1), 0, 3).ends_with("3 uploads to it are queued and will be cancelled."));
        assert!(t(None, 1, 2).ends_with("1 running and 2 queued uploads to it will be cancelled."));
    }
}
