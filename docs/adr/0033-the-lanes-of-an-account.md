# 0033: The lanes of an account

Date: 2027-01-01. Status: accepted.

## Context
A person moves 50,000 emails. New mail, a folder that they open and the search must work as usual while the move goes on. One worker did the reads and the changes of an account in turns (ADR 0006, "A large change and the sync take turns"), so each page waited for the group of changes before it.

## Decision
- **An account has three lanes.** Each lane is a task that does one thing at a time:
  - **Outbox** (`crates/sync/src/outbox_lane.rs`): the emails to send.
  - **Read** (`account.rs`, `syncing.rs`): the folder list, the pages of a sync, older pages, an opened folder, the search. Also the copies of drafts on the server: see "Both locks".
  - **Changes** (`change_lane.rs`): the queue, the hidden folders and the moves of folders.
- **Read and Changes run together only when the source can do it.** `Worker::two_lanes` is the one place that says so, from what the source can do and not from the name of a provider:
  - **A server with a log of its changes** (`DeltaKind::History`) whose moves give no new id (`object_ids`): the Gmail API, Outlook and JMAP. The next sync has each change that a read missed.
  - **A source that compares folders** (IMAP, also for Gmail), when the account may have 4 connections or more (`MailSemantics::max_connections`): see "IMAP". With 3 or fewer (Microsoft) it has one lane, and the round of ADR 0006 stays.
- An account has one lane until its source said what it can do.
- **Two locks**: `Signals::reads` and `Signals::changes`. Work that needs both takes `reads` first. With one lane, a slice of the queue holds `reads`.
- **Each lane has its own back-off.** What only the person can correct (the sign-in, a blocked account) stops both lanes. A good answer after a failure starts the other lane again. Only the Read lane asks for the keyring.
- **The state of the account** is the worst of the two lanes, so a failed change shows while the sync works.

### IMAP
A move over IMAP gives an email a new id, and a source that compares folders keeps a wrong answer. So over IMAP the two lanes run together at the server, but not in the store:
- **A connection for the changes** (`crates/imap/src/lib.rs`), inside the limit of the account. It takes a spare place of IDLE, else the place of the second reader, and never the last place of IDLE. Each connection has its own open mailbox, `UIDVALIDITY` and `MODSEQ`. When the server refuses one more connection, the changes and the sync share one and take turns, and the person sees no error. Hyperbox asks for the connection again after 5 minutes.
- **An answer is saved between two groups of changes** (`Worker::read_beside_changes`). It is asked for while the changes go on. Then it waits for the group that runs, which ends the slice, and is saved under `Signals::changes`. So each move that the answer can show has ended, and the queue knows the new ids.
- **A group without new ids asks once more.** Without `UIDPLUS`, or after a lost connection, nothing tells where an email went, and the first answer can have it in two folders. The second request runs under `Signals::changes`, so no change crosses it. It costs one more request and no wait for the rest of the changes.
- So a page waits for one group of changes at most (`pace.rs` keeps a group near one second), and the changes wait only for a save.
- **A server report waits for 2 seconds at most after the last sync** (`AFTER_SYNC`). In ADR 0006 it waits as long as the last sync took, to give the changes their time. Here the changes have their own lane, and after the first sync of a large account new mail would wait for minutes.
- **Only a person interrupts a page of the sync** (`syncing::Asks`, `Signals::reads_now`). When the server watches the open folder too, a large move out of it makes a report each second, and each report reads the page of that folder. These reads take turns with the pages of the sync. If each one stopped the page that runs, no page would end, and new mail would wait for the end of the move.
- **A person stops one page for 2 seconds at most** (`STOPPED_FOR`), then it goes first once. A large move empties the list on the screen, and the app asks for the next page of the folder again and again. New mail must come also then. A request of the person waits for one page of the sync at most.

### Both locks
Nothing else of the account runs during these:
- **The count of the emails that a delete of a whole folder takes**, and what is in a folder in Trash that the person deletes forever.
- **A change of a whole folder and its Undo**, from the list until the jobs are in the queue. A job that ends between the list and the plan is in neither of them.
- **The copy of a draft.** The server gives it a new id, and a page with that id must not come before the id is saved.
- **A rename or a move of a folder whose id is its path** (IMAP, `path_renames.rs`, `folder_moves/by_path.rs`), and a new folder there, from the request until the new ids are saved. When nobody knows the paths of the server (a stop, a lost answer), also the look at them, before the next read or change.
- **The end of the account's tasks**, when the person removes the account.

### An answer and a change that cross
A read can begin before a change and end after it. Each place that saves an answer:

| Place | What keeps it right |
| --- | --- |
| An answer from before the change | The ended changes go on top of it (`finished.rs`), then the jobs that wait. The next sync asks the server for each message that they covered. IMAP: an id that a move ended is not saved again. |
| An IMAP answer from the middle of a move | It can have the email in the folder that it left and in the new one. The queue knows the new id before the save, so the email shows one time. Without a new id, the answer is asked for again with no change beside it. |
| An email that the other IMAP connection took away | No error: the server leaves it out, and after `EXPUNGEISSUED` the request goes once more. |
| An email that moved after a page looked into the folder that it left, and before the page looked into the other one | The page has it in both folders, under the old id, and the store has the new id. When the new copy goes, the source says `Deleted` for its own id too (`resolve_gone`), else the email would stay in the store for good. |
| A mailbox that the other IMAP connection emptied after it opened | The list has no mail, and the count from the open is old. Hyperbox opens the mailbox again (`Session::hides_mail`): without a count it is empty, and with a count that no message belongs to, the server hides its mail, which is an error. |
| A change that failed meanwhile | Its job is gone and the message is as the server had it. The message is asked for again. |
| The cursor of a page | It is saved with the page. What the page misses is in the log after it. IMAP: the cursor has what the page saw of each folder, so the next sync finds the rest. A page that is asked for again starts from the same cursor (`Recent` in `crates/imap/src/moves.rs`). |
| A full sync that starts during a page | The page is saved, its cursor is not: the full sync begins at its first page. |
| The end of a full sync removes what no page named | Not a message with a job, or with a change that ended since the first page. A message with a job is asked for at the end: the server can say "not found" to the job, and no later sync names that message. |
| A cursor that expired | The full sync starts under `reads`. The queue stays as it is. |
| Folders that are gone (`departed`) | A message goes only when it is in no folder here and no job waits for it. |
| Old mail in Trash and Spam (`leftovers`) | Only for IMAP. The answer of the server is saved as a page is, between two groups of changes. |
| A page of the search, an older page, an opened folder | The same save as a page of the sync, with the last change before the request. When a move gave a match of the search a new id meanwhile, the search asks once more, with no change beside it. |
| A folder list and a hidden folder | The hides that ended since the request go on top of the list (`DoneHides`), then the ones that wait. |
| A folder list and a rename of a folder | Where the folder keeps its id (ADR 0006), a rename needs no lock. Over IMAP it takes both. A rename that waits is tried once in each round of the Read lane, before the list, and the store keeps the names until it ends (`renames.rs`). |
| A folder list and a move of a folder | The moves that ended go on top of the list (`DoneMoves`), then the ones that wait. Two minutes count from the request of the list, not from its answer. Only one task at a time sends the moves (`move_turn`), and a rename waits for them. A folder that gets a new id with its move is read again. Over IMAP the move takes both locks. |
| A folder list and a delete of a folder | In Trash: as a move, with the name too. A deleted label (Gmail): the lists and the pages lose it until the app closes, and the ids of labels that came back with Undo are corrected (`label_deletes.rs`). One task at a time sends the deletes and the moves (`move_turn`). |
| "Delete forever" of a folder in Trash | The lists that the person says yes to: both locks. Then the emails and the folders go in the lane of the changes. Over IMAP the delete of the folders takes both locks. A list from before the end of the delete loses the folders (`whole_folder/removing.rs`). |
| A delete of a folder in groups (IMAP, where Trash takes no folder) | The Read lane starts each round and holds no lock there. The list of the emails and the delete of the empty folders take both locks, and the emails go in the lane of the changes (`folder_moves/groups.rs`). |
| The list of a whole folder, also of one that the person selected | Both locks. The list waits for the group of changes that runs, and not for the rest of them. New mail waits for the list. The jobs then go in the lane of the changes. |
| The progress of a large change | One lane at a time, from the read of the numbers to the last event (`progress.rs`). |
| A blocked account, or a refused sign-in | Both lanes wait. The jobs stay in the queue. |
| The account is removed, or the app closes | The requests are dropped and both locks are taken, so no save comes later. |
| The app stops in the middle of a change | The job is still in the queue and goes again. The change is safe two times. |

### The rate
- All lanes and the calendar share one limiter for each account or mailbox. Sync and Bulk share the units in equal parts when both wait (ADR 0006), and a request of the person goes first.
- **Outlook takes 4 requests of a mailbox at once**, for mail and calendar together (`MailboxLimit`).
- **A "slow down" holds all lanes** for the time of the server. A request that waited for a free place looks at the hold again before it goes out.

### The log of our own changes
The sync after a large move reads the log of that move first, and new mail is behind it.
- **Outlook** names each message that left a folder, and one request for each message said where it went. For a move of this computer the answer is known (`crates/graph/src/mail/own_moves.rs`): no request. When another device moves the message on, the delta of the folder in between says so. Only if that delta does not name a message that came and left between two syncs, and the message is deleted for good, it stays here until the next full sync.
- **JMAP** gives at least 250 changes in one answer: most of them are only flags and mailboxes.

## Why not
- **More than one connection for the changes over IMAP.** Most servers take few connections, and two moves at once into one mailbox are not faster.
- **An IMAP answer saved during a group.** A new id comes only with the end of its group, and the app would show the email two times until then.
- **More than one read at a time.** An older answer could then replace a newer one. Two lanes need only the order of a read and a change, which the clock of `finished` has.

## Checks
- `crates/sync/tests/whole_folder/model.rs`: random changes, Undo, lost answers, refusals, restarts and expired cursors during a sync that never stops, for the three providers, against a model. `HB_LANE_SEEDS=0..500` runs more than the default.
- `crates/sync/tests/lanes_wire.rs`: the real clients on fake servers. `HB_LANE_EMAILS=5000` runs a large one. Over IMAP also random work of the person and of another device, with a stop in the middle (`HB_LANE_SEEDS=0..200`), and an account with few connections.
- `crates/imap/tests/servers/change_connection.rs`: a move at each command of a sync, and a server that refuses the connection.
- `crates/sync/tests/lanes.rs`: which source has two lanes, and a stop in the middle.
