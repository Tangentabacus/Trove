# Alerts

Trove tells people about serious problems while they are not looking at it: by email, on the phone, or both. Without either, problems are only shown on the overview page.

## 1. Problems

A problem is something that is wrong now. The server looks for them once a minute, and `get_status` lists them in `problems`, each with `kind`, `about` (an ID or path), `serious`, `title`, `text`, `detail` and `since`.

| Kind | When | Serious | Told after |
|---|---|---|---|
| `folder_missing` | The directory or disk of a folder is not there | yes | 10 minutes |
| `disk_low` | Less space is free than `min_free_bytes`, so uploads are refused | yes | 10 minutes |
| `files_damaged` | Files on the server's disk are damaged | yes | at once |
| `change_held` | A computer changed or deleted so many files at once that Trove waits for an answer | yes | at once |
| `sync_stopped` | A computer has stopped syncing a folder and waits for its user | yes | 1 hour |
| `snapshot_old` | The nightly copy of the database has failed for 3 days | yes | 1 hour |
| `backup_damaged` | Files read back from the [backup](storage.md#8-backup-and-restore) were damaged | yes | at once |
| `backup_old` | There has been no complete backup for 3 days | yes | at once |
| `backup_failed` | The last backup did not finish. It is tried again every hour | no | 3 hours |
| `restore_stopped` | Files cannot be brought back from the backup at the moment | yes | 10 minutes |
| `device_silent` | A computer has not been heard from for `silent_after_days` | no | 1 hour |
| `away_sign_in` | Access away from home is on, and the server is not signed in to Tailscale | no | 1 hour |
| `away_ends` | The server's sign-in to Tailscale ends within two weeks | no | at once |
| `server_full` | The server has been [at its limit](live.md#2-at-its-limit) for 2 hours without a pause of 10 minutes | no | at once |
| `alerts_lost` | Alerts by email or phone do not arrive | no | at once, by the other way |

**News** is told once and is not a problem: the super admin signed in, somebody gave a wrong code for it, or the command on the server gave it a new key ([keys.md §2](keys.md#the-super-admin)). It says from which address. It does not show on the overview page, because the log has it.

Single files that cannot sync are not problems in this sense. They are shown on the overview page and in the app.

**Adding a kind** takes one function in `crates/server/src/problems.rs` that returns the problem for as long as it lasts, and its name in `SOURCES`. The page, the messages, the reminders and the word that it is solved follow by themselves.

## 2. Messages

- Everything there is to say at one moment goes into one message.
- A serious problem that lasts is repeated every 3 days. Others are told once.
- When a problem that people were told about has been gone for 30 minutes, they are told that it is solved. One that comes and goes within that time sends nothing.
- If no way works, the server tries again after 2 minutes, then 4, up to every hour. What is over by then is not told any more.
- What was told is stored, so a restart repeats nothing. If the database cannot be written, for example because the disk is full, alerts still go out.

A server that is off, or has no internet connection, cannot send anything. The app on the computers shows when it cannot reach the server.

## 3. Ways

Only the super admin can change them. `update_alerts` takes `email`, `push` or both. Null turns one off. What is left out stays as it is.

**Email**: `{"to", "host", "port", "user", "password", "from"}`. Only `to` and `host` are required. `port` is 465 if left out, `user` is `to`, and `from` is `user`. Port 465 is encrypted from the start, and any other port must offer STARTTLS. There is no way to send without encryption, and the mail server needs a publicly trusted certificate. The password is stored in the server's database, because it is needed each time. No response and no event contains it; `password_set` says whether there is one. If the server, port or user changes, it has to be entered again.

**Phone**: `{"url"}`, the address of a topic of [ntfy](https://ntfy.sh), an open source app for Android and iPhone that needs no account. `https://ntfy.sh/<name>` uses the public service, and your own ntfy server works too. Whoever knows the name of a topic can read it, so the web page makes a random one.

`test_alerts` sends a message by every way at once and returns whether each of them worked.

## 4. What messages contain

They pass through other people's servers, so they name folders, computers and keys, and never files or directories. The email also has the address of the server. `detail` can say more, and is only shown in Trove.
