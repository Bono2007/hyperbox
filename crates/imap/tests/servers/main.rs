//! `ImapSource` against fake IMAP and SMTP servers that the tests start in-process, over TLS
//! with a test certificate. No network, no real accounts.

mod connect;
mod delete_forever;
mod hardening;
mod imap;
mod kept;
mod limits;
mod long_sets;
mod mail_gone;
mod marks;
mod message_id_index;
mod moves;
mod no_uidnext;
mod notify;
mod pin;
mod refused_mail;
mod setup;
mod shared;
mod smtp;
mod unopened;
mod watch;
