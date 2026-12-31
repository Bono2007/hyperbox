//! Mailboxes: what each one lists as a
//! query on the store, and the sidebar's list of an Account's Folders. Pure functions; the
//! bridge objects (`ThreadListModel`, `Mailboxes`) run them.

use std::collections::{HashMap, HashSet};

use hyperbox_core::archive;
use hyperbox_core::contract::model::{Account, AccountId, Folder, FolderId, FolderRole};
use hyperbox_core::contract::query::{Clause, FolderRef, Query, Term};
use serde::Serialize;
use serde_json::Value;

/// A mailbox the list can show, in one Account or in all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Mailbox {
    #[default]
    Inbox,
    Starred,
    Sent,
    Drafts,
    Archive,
    Spam,
    Trash,
    /// A Folder by its ID, because two Folders of an Account can have the same name (a Gmail
    /// label is a Folder, labels.md).
    Folder(FolderId),
}

impl Mailbox {
    /// The mailbox of a sidebar key (`inbox`, `starred`, `sent`, `drafts`, `archive`, `spam`,
    /// `trash`), or `folder` when there is one.
    pub fn parse(key: &str, folder: Option<FolderId>) -> Option<Self> {
        if let Some(id) = folder {
            return Some(Mailbox::Folder(id));
        }
        Some(match key {
            "inbox" => Mailbox::Inbox,
            "starred" => Mailbox::Starred,
            "sent" => Mailbox::Sent,
            "drafts" => Mailbox::Drafts,
            "archive" => Mailbox::Archive,
            "spam" => Mailbox::Spam,
            "trash" => Mailbox::Trash,
            _ => return None,
        })
    }
}

/// The roles that put a Message somewhere other than the Archive. Gmail has no Archive label:
/// its Archive is the mail outside these (reading.md "Mailboxes").
const NOT_ARCHIVED: [FolderRole; 5] = [
    FolderRole::Inbox,
    FolderRole::Sent,
    FolderRole::Drafts,
    FolderRole::Trash,
    FolderRole::Spam,
];

fn clause(negated: bool, term: Term) -> Clause {
    Clause { negated, term }
}

fn role(negated: bool, role: FolderRole) -> Clause {
    clause(negated, Term::In(FolderRef::Role(role)))
}

/// The Folder an Account's Archive mailbox lists ([`archive_folder`]), else `None`: then it
/// lists the mail outside the other mailboxes.
pub fn archive_folder<'a>(account: &Account, folders: &'a [Folder]) -> Option<&'a Folder> {
    if archive::choice(&account.settings).is_some() {
        return archive::target(&account.settings, folders).folder();
    }
    folders.iter().find(|f| f.role == Some(FolderRole::Archive))
}

/// What `mailbox` lists. With `account`, only that Account's mail; `archive` is its Archive
/// Folder ([`archive_folder`]). Starred leaves out Trash and Spam, as a search does.
pub fn query(mailbox: &Mailbox, account: Option<AccountId>, archive: Option<&Folder>) -> Query {
    let mut clauses = match mailbox {
        Mailbox::Inbox => vec![role(false, FolderRole::Inbox)],
        Mailbox::Starred => vec![
            clause(
                false,
                Term::Is(hyperbox_core::contract::query::State::Starred),
            ),
            role(true, FolderRole::Trash),
            role(true, FolderRole::Spam),
        ],
        Mailbox::Sent => vec![role(false, FolderRole::Sent)],
        // Gmail keeps the Draft label on a discarded draft.
        Mailbox::Drafts => vec![
            role(false, FolderRole::Drafts),
            role(true, FolderRole::Trash),
        ],
        Mailbox::Spam => vec![role(false, FolderRole::Spam)],
        Mailbox::Trash => vec![role(false, FolderRole::Trash)],
        Mailbox::Archive => match archive.filter(|_| account.is_some()) {
            Some(f) if f.role == Some(FolderRole::Archive) => {
                vec![role(false, FolderRole::Archive)]
            }
            Some(f) => vec![clause(false, Term::In(FolderRef::Id(f.id)))],
            None => NOT_ARCHIVED.iter().map(|r| role(true, *r)).collect(),
        },
        Mailbox::Folder(id) => vec![clause(false, Term::In(FolderRef::Id(*id)))],
    };
    if let Some(account) = account {
        clauses.push(clause(false, Term::Account(account)));
    }
    Query { clauses }
}

/// What `mailbox` lists over all Accounts: [`query`] without the Accounts that are out of the
/// unified mailboxes ([`in_unified`]).
pub fn unified_query(mailbox: &Mailbox, accounts: &[Account]) -> Query {
    let mut query = self::query(mailbox, None, None);
    query.clauses.extend(
        accounts
            .iter()
            .filter(|a| !in_unified(a))
            .map(|a| clause(true, Term::Account(a.id))),
    );
    query
}

/// Whether the Account's mail is in the unified mailboxes, their counts, the badge and the
/// new-mail notifications (Settings › the account › "Show in Unified Inbox"). On unless the
/// person turned it off.
pub fn in_unified(account: &Account) -> bool {
    account.settings[UNIFIED] != Value::Bool(false)
}

/// The Account's settings with its [`in_unified`] choice.
pub fn with_unified(settings: &Value, on: bool) -> Value {
    let mut settings = settings.clone();
    if !settings.is_object() {
        settings = Value::Object(Default::default());
    }
    if let Some(map) = settings.as_object_mut() {
        if on {
            map.remove(UNIFIED);
        } else {
            map.insert(UNIFIED.into(), Value::Bool(false));
        }
    }
    settings
}

const UNIFIED: &str = "unified";

/// How a sidebar row counts its mail (reading.md "Mailboxes"): unread for the Inbox and the
/// user's Folders, every thread for Drafts, nothing for the rest and for Gmail categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Counted {
    Unread,
    Total,
    None,
}

/// One row under an open Account in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row<'a> {
    /// `inbox`, `starred` … for a mailbox; empty for a Folder.
    pub key: &'static str,
    /// The Folder that the row opens; `None` for a mailbox.
    pub folder: Option<&'a Folder>,
    /// What the row shows: the own name of a Folder (`Clients`).
    pub label: String,
    pub icon: &'static str,
    /// 0 at the top level; 1 for a sub-folder, and so on.
    pub depth: usize,
    pub counted: Counted,
}

/// The mailboxes every Account has, in sidebar order: key, label, icon, count.
pub const MAILBOXES: [(&str, &str, &str, Counted); 7] = [
    ("inbox", "Inbox", "inbox", Counted::Unread),
    ("starred", "Starred", "star", Counted::None),
    ("sent", "Sent", "send", Counted::None),
    ("drafts", "Drafts", "file", Counted::Total),
    ("archive", "Archive", "archive", Counted::None),
    ("spam", "Spam", "spam", Counted::None),
    ("trash", "Trash", "trash", Counted::None),
];

/// Gmail's inbox categories as the Gmail source lists them (label id, name), in Gmail's order.
/// They show as a group after Trash, with no count (owner decision).
const CATEGORIES: [&str; 4] = [
    "CATEGORY_PROMOTIONS",
    "CATEGORY_SOCIAL",
    "CATEGORY_UPDATES",
    "CATEGORY_FORUMS",
];

/// The sidebar rows of an Account: its mailboxes, its Gmail categories, then its own Folders,
/// each one under its parent. Folders with the same parent are in the order of the provider, and
/// those without a place in it follow A to Z. Folders with a role are the mailboxes above
/// (Important stays hidden), so a Folder inside one of them is at the top level.
pub fn rows(folders: &[Folder]) -> Vec<Row<'_>> {
    let mut rows: Vec<Row> = MAILBOXES
        .iter()
        .map(|&(key, label, icon, counted)| Row {
            key,
            folder: None,
            label: crate::i18n::tr(label),
            icon,
            depth: 0,
            counted,
        })
        .collect();
    for id in CATEGORIES {
        if let Some(f) = folders.iter().find(|f| f.remote_id == id) {
            rows.push(folder_row(f, 0, Counted::None));
        }
    }
    let mut own: Vec<&Folder> = folders
        .iter()
        .filter(|f| f.role.is_none() && !CATEGORIES.contains(&f.remote_id.as_str()))
        .collect();
    own.sort_by_cached_key(|f| {
        let place = (f.order.is_none(), f.order);
        (place, natural(&f.name), f.name.clone(), f.id.0)
    });
    let shown: HashSet<FolderId> = own.iter().map(|f| f.id).collect();
    let mut inside: HashMap<Option<FolderId>, Vec<&Folder>> = HashMap::new();
    for f in own {
        let parent = f.parent.filter(|id| shown.contains(id));
        inside.entry(parent).or_default().push(f);
    }
    // The last one is the next row, so the Folders inside one come right after it.
    let mut next: Vec<(&Folder, usize)> = Vec::new();
    let mut open = |next: &mut Vec<_>, parent, depth| {
        let children = inside.remove(&parent).unwrap_or_default();
        next.extend(children.into_iter().rev().map(|f| (f, depth)));
    };
    open(&mut next, None, 0);
    while let Some((f, depth)) = next.pop() {
        rows.push(folder_row(f, depth, Counted::Unread));
        open(&mut next, Some(f.id), depth + 1);
    }
    rows
}

/// The key that puts names A to Z, with `a` beside `A` and "2" before "10": each character, and
/// a run of digits as one number (its length without zeros, then its digits).
fn natural(name: &str) -> Vec<(char, usize, String)> {
    let name = name.to_lowercase();
    let mut key = Vec::new();
    let mut rest = name.as_str();
    while let Some(first) = rest.chars().next() {
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let digits = &rest[..rest.len() - after.len()];
        if digits.is_empty() {
            key.push((first, 0, String::new()));
            rest = &rest[first.len_utf8()..];
        } else {
            let number = digits.trim_start_matches('0');
            key.push(('0', number.len(), number.to_owned()));
            rest = after;
        }
    }
    key
}

fn folder_row(f: &Folder, depth: usize, counted: Counted) -> Row<'_> {
    Row {
        key: "",
        folder: Some(f),
        label: f.name.clone(),
        icon: "folder",
        depth,
        counted,
    }
}

/// The query that counts a row of `account`.
pub fn row_query(row: &Row, account: &Account, folders: &[Folder]) -> Query {
    let mailbox = Mailbox::parse(row.key, row.folder.map(|f| f.id)).unwrap_or(Mailbox::Inbox);
    query(&mailbox, Some(account.id), archive_folder(account, folders))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperbox_core::contract::source::FolderRights;

    fn folder(id: i64, remote_id: &str, name: &str, role: Option<FolderRole>) -> Folder {
        Folder {
            id: FolderId(id),
            account: AccountId(1),
            remote_id: remote_id.into(),
            name: name.into(),
            role,
            parent: None,
            holds_mail: true,
            hidden: false,
            order: None,
            rights: FolderRights::all(),
        }
    }

    fn inside(parent: i64, folder: Folder) -> Folder {
        Folder {
            parent: Some(FolderId(parent)),
            ..folder
        }
    }

    /// The label and the depth of each own Folder.
    fn own(folders: &[Folder]) -> Vec<(String, usize)> {
        rows(folders)
            .into_iter()
            .skip(MAILBOXES.len())
            .map(|r| (r.label, r.depth))
            .collect()
    }

    /// Folders at the top level with these names, in the order of the sidebar.
    fn sorted(names: &[&str]) -> Vec<String> {
        let folders: Vec<Folder> = (1..)
            .zip(names)
            .map(|(id, name)| folder(id, name, name, None))
            .collect();
        own(&folders).into_iter().map(|(label, _)| label).collect()
    }

    #[test]
    fn archive_is_the_archive_folder_or_the_mail_outside_the_other_mailboxes() {
        let imap = [folder(1, "Archive", "Archive", Some(FolderRole::Archive))];
        assert_eq!(
            query(&Mailbox::Archive, Some(AccountId(1)), imap.first()),
            Query {
                clauses: vec![
                    role(false, FolderRole::Archive),
                    clause(false, Term::Account(AccountId(1)))
                ]
            }
        );
        let gmail = query(&Mailbox::Archive, Some(AccountId(1)), None);
        assert_eq!(gmail.clauses.len(), 6);
        assert!(gmail.clauses[..5].iter().all(|c| c.negated));
        // All accounts: no Account clause, and the same rule for every Account.
        assert_eq!(
            query(&Mailbox::Archive, None, imap.first()).clauses.len(),
            5
        );
        // A chosen folder with no role: the Archive mailbox lists that folder.
        let chosen = folder(2, "Work/Done", "Done", None);
        assert_eq!(
            query(&Mailbox::Archive, Some(AccountId(1)), Some(&chosen)).clauses[0],
            clause(false, Term::In(FolderRef::Id(FolderId(2))))
        );
    }

    #[test]
    fn a_folder_lists_by_its_id_in_its_account() {
        let q = query(&Mailbox::Folder(FolderId(7)), Some(AccountId(2)), None);
        assert_eq!(
            q.clauses,
            [
                clause(false, Term::In(FolderRef::Id(FolderId(7)))),
                clause(false, Term::Account(AccountId(2)))
            ]
        );
        assert_eq!(
            Mailbox::parse("inbox", Some(FolderId(7))),
            Some(Mailbox::Folder(FolderId(7)))
        );
        assert_eq!(Mailbox::parse("outbox", None), None);
    }

    #[test]
    fn each_of_two_folders_with_one_name_has_its_own_row_and_number() {
        let folders = [
            folder(1, "Work/2026", "2026", None),
            folder(2, "Home/2026", "2026", None),
        ];
        let account = &hyperbox_demo::demo_accounts()[0];
        let rows = rows(&folders);
        let own = &rows[MAILBOXES.len()..];
        assert_eq!(own.len(), 2);
        for (row, folder) in own.iter().zip(&folders) {
            assert_eq!(row.folder, Some(folder));
            assert_eq!(
                row_query(row, account, &folders).clauses[0],
                clause(false, Term::In(FolderRef::Id(folder.id)))
            );
        }
    }

    #[test]
    fn unified_mailboxes_leave_out_the_accounts_turned_off() {
        let mut accounts = hyperbox_demo::demo_accounts();
        accounts[0].settings = serde_json::json!({ "sync_days": 30 });
        assert!(accounts.iter().all(in_unified), "on by default");
        assert_eq!(
            unified_query(&Mailbox::Starred, &accounts),
            query(&Mailbox::Starred, None, None)
        );

        accounts[1].settings = with_unified(&accounts[1].settings, false);
        accounts[0].settings = with_unified(&accounts[0].settings, false);
        assert!(!in_unified(&accounts[0]) && !in_unified(&accounts[1]));
        assert_eq!(accounts[0].settings["sync_days"], 30, "other settings stay");
        let q = unified_query(&Mailbox::Inbox, &accounts);
        assert_eq!(
            q.clauses[1..],
            [
                clause(true, Term::Account(accounts[0].id)),
                clause(true, Term::Account(accounts[1].id))
            ]
        );

        accounts[0].settings = with_unified(&accounts[0].settings, true);
        assert_eq!(accounts[0].settings, serde_json::json!({ "sync_days": 30 }));
    }

    #[test]
    fn rows_are_mailboxes_then_categories_then_folders_a_to_z_with_children() {
        let folders = [
            folder(1, "INBOX", "Inbox", Some(FolderRole::Inbox)),
            folder(2, "IMPORTANT", "Important", Some(FolderRole::Important)),
            folder(3, "Label_3", "travel", None),
            inside(3, folder(4, "Label_4", "2026", None)),
            folder(5, "CATEGORY_SOCIAL", "Social", None),
            folder(6, "Label_6", "Legal", None),
            folder(7, "CATEGORY_PROMOTIONS", "Promotions", None),
        ];
        let shown: Vec<(String, usize, Counted)> = rows(&folders)
            .into_iter()
            .map(|r| (r.label, r.depth, r.counted))
            .collect();
        let names: Vec<&str> = shown.iter().map(|(l, ..)| l.as_str()).collect();
        assert_eq!(
            names,
            [
                "Inbox",
                "Starred",
                "Sent",
                "Drafts",
                "Archive",
                "Spam",
                "Trash",
                "Promotions",
                "Social",
                "Legal",
                "travel",
                "2026"
            ]
        );
        assert_eq!(shown[7].2, Counted::None, "a category has no count");
        assert_eq!(shown[11].1, 1, "a sub-folder is one level in");
        assert_eq!(shown[3].2, Counted::Total, "Drafts counts every thread");
    }

    #[test]
    fn a_folder_is_right_under_its_parent_at_every_level() {
        let folders = [
            inside(3, folder(1, "a", "Deep", None)),
            folder(2, "b", "Work", None),
            inside(2, folder(3, "c", "Clients", None)),
            folder(4, "d", "Home", None),
            inside(2, folder(5, "e", "Admin", None)),
            folder(6, "f", "Work A", None),
            // Its parent is not in the list.
            inside(99, folder(7, "g", "Lost", None)),
        ];
        let expected = [
            ("Home", 0),
            ("Lost", 0),
            ("Work", 0),
            ("Admin", 1),
            ("Clients", 1),
            ("Deep", 2),
            ("Work A", 0),
        ];
        assert_eq!(own(&folders), expected.map(|(l, d)| (l.to_owned(), d)));
    }

    #[test]
    fn a_folder_inside_a_mailbox_is_at_the_top_level_with_its_own_folders() {
        let folders = [
            folder(1, "INBOX", "Inbox", Some(FolderRole::Inbox)),
            inside(1, folder(2, "INBOX.Work", "Work", None)),
            inside(2, folder(3, "INBOX.Work.2026", "2026", None)),
        ];
        assert_eq!(own(&folders), [("Work".into(), 0), ("2026".into(), 1)]);
    }

    #[test]
    fn a_slash_in_a_name_is_a_part_of_the_name() {
        let folders = [
            folder(1, "In/Out", "In/Out", None),
            inside(1, folder(2, "x", "/", None)),
        ];
        assert_eq!(own(&folders), [("In/Out".into(), 0), ("/".into(), 1)]);
    }

    #[test]
    fn names_sort_a_to_z_with_numbers_by_value() {
        assert_eq!(
            sorted(&["10", "b", "2", "A", "a", "B", "01", "1"]),
            ["01", "1", "2", "10", "A", "a", "B", "b"]
        );
        assert_eq!(
            sorted(&["Q10 b", "Q9", "q10 a", "Q", "2026-12", "2026-2"]),
            ["2026-2", "2026-12", "Q", "Q9", "q10 a", "Q10 b"]
        );
        // Special letters come after z, and a number can be longer than any integer type.
        assert_eq!(
            sorted(&["ärzte", "Zoo", "Éclair", "École", "_", "-1"]),
            ["-1", "_", "Zoo", "ärzte", "Éclair", "École"]
        );
        let long = "9".repeat(60);
        assert_eq!(sorted(&[&long, "10"]), ["10", &long]);
    }

    #[test]
    fn the_order_of_the_provider_comes_first() {
        let placed = |id, name: &str, order| Folder {
            order,
            ..folder(id, name, name, None)
        };
        let folders = [
            placed(1, "Alpha", None),
            placed(2, "Zoo", Some(1)),
            placed(3, "Item 10", Some(7)),
            placed(4, "Item 2", Some(7)),
            placed(5, "Bills", Some(2)),
        ];
        assert_eq!(
            own(&folders)
                .into_iter()
                .map(|(l, _)| l)
                .collect::<Vec<_>>(),
            ["Zoo", "Bills", "Item 2", "Item 10", "Alpha"]
        );
    }
}
