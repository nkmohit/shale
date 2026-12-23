# Multi-Device Sync

Shale can keep several of your devices in step through a folder that you own. It is **off by default**, there is no Shale-hosted service, and everything is encrypted on your device before it is written.

## Setup

1. Pick a folder that all your devices share, for example inside Dropbox, iCloud Drive, or a Syncthing share.
2. On the first device, open **Settings → Data → Multi-Device Sync**, enter the full path and a passphrase of at least 12 characters, and click **Turn on sync**.
3. Wait until the folder has reached the other devices, then do the same there with the **same passphrase**.

Shale then syncs at startup, every 5 minutes, and whenever you click **Sync now**. Results and problems appear as notifications and in the same card.

A forgotten passphrase cannot be recovered. Your local data is not affected: turn sync off, empty the folder, and set it up again.

## What is synced

| Synced | Stays on the device |
| --- | --- |
| Conversations with every branch, attachments, tool calls, token usage | API keys, MCP servers and their environment and header values |
| Conversation title, pin, folder, preset | Provider configurations and base URLs |
| Folders, assistant presets, prompt templates | "Always allow" tool permissions |
| Send mode, reduced motion, focus rings, budget settings, auto-title mode | Theme, fonts, layout, shortcut, tray, and active model |
| | Knowledge folders and indexes, Arena sessions, local attachment paths and web addresses (only the host of an attached page is sent), prompt use counts |

The left column is an allowlist in code (`RecordKind` and `SYNCED_PREFERENCES` in `crates/shale-store/src/sync/records.rs`). Text that you paste into a chat is part of the chat, so a secret inside a message is synced, encrypted, with that message.

## How edits merge

- **Branches never conflict.** Messages are immutable siblings, so replies written on two devices become two branches. Your visible branch moves forward only if it was continued on another device.
- **Different fields merge.** A rename on one device and a pin on another both apply.
- **The same field edited on two devices:** the later change is used on every device. The other value is kept in the `sync_conflicts` table until the chat is deleted, also if sync has been turned off since. For messages, presets, and prompt templates it is also kept as a visible copy.
- **Deletions never remove work the deleting device had not seen.** If a chat was deleted on one device while another added a reply, the whole chat stays and returns to the device that deleted it.
- **Settings merge one by one.** Changing one setting sends only that setting. A window that still shows older values does not send those back.
- **Joining does not override.** Where a joining device disagrees with the existing data, the existing data is used and your version is kept as described above. If your version is an earlier state that the sync folder already contains, it is not a conflict and no copy is made. Copies are therefore made only after the whole folder has been read.
- **A reply that was cut off never replaces the finished one**, and is not kept as a copy if the finished one contains all of it.

"Later" is the time at which a device recorded the change, which is its next sync after the edit. A recorded time is always later than every change the device had already received, so clocks that disagree only affect which of two independent edits counts as the later one.

## On-disk format

```text
<folder>/shale-sync/
├── vault.json                              # vault id, KDF salt, passphrase check (plaintext)
└── devices/<device id>/<number>.shalesync  # append-only, encrypted change files
```

- Each device writes only below its own random id, so file-syncing tools never see two writers for one file. Files are numbered from 1, written atomically, and never changed afterwards.
- The key is derived with PBKDF2-HMAC-SHA256 (600,000 iterations, random salt). Only the derived key is stored, in the OS keychain under `sync:key`. The passphrase is not stored.
- Files are compressed and sealed with AES-256-GCM. The vault id, device id, and file number are authenticated, so a file cannot be altered, swapped, or renamed unnoticed.
- Every file lists what its author had already read from other devices. A reader waits until it has read the same, so a reply is never applied before the message it answers.
- A damaged, partial, or missing file changes nothing. That device's later files wait, other devices continue, and the read is retried on the next run. While anything is waiting, Shale says so instead of reporting a complete sync, and "Last synced" keeps the time of the last complete one. After an hour it is shown as a problem.
- If files that this device wrote are missing from the folder, it sends nothing until they are back.
- Every file names the exact file before it in the same log, so a file that was replaced by another one with the same number is noticed.
- Files start with a short hash of the vault id. A device directory of another vault, left by a device that was set up before the folder had synced, is skipped.

## Restored backups and copied databases

A database that is restored from a backup, or copied to another machine, must not continue the log it had written, because newer files with the same numbers may exist. Shale therefore remembers which database file owns its device id. A restored or copied file is a different one, so it rejoins under a **new device id** before it writes anything, even if the newer files have not been downloaded yet. It follows its old log like that of any other device and sends its own unsent changes again under the new id.

Everything in the restored database counts as older than what the same computer sent after the backup:

- Later values win. A restored text that differs and was never sent before is kept as a visible copy, because nobody can tell whether it was edited before or after the restore.
- Later deletions stay. **Restoring a backup does not bring a deleted chat back while sync is on:** the first sync at startup deletes it again. To get it back, disconnect the sync folder (for example, rename it) before you start Shale with the restored database, turn sync off, and export the chat. A chat in which you wrote a new message after the restore and before the first sync is kept. If you only edited or renamed something in it, it is deleted.

Two checks cover a backup tool that writes into the existing file, where the database looks unchanged: the newest 16 files of the log are compared with the ones in the folder, and the files of other devices show how much of the log they have read. If the newer files arrive only after the restored computer has used their numbers itself, the folder can hold a mix of both logs. The computer then changes its id and sends its part again, and all devices skip what is left of the old part. Until it has done so, other devices report a damaged file. A replaced file that is further back than 16 files is not noticed. In that case, start over as described under Limits.

**What the folder's host can still see:** the number of devices, the number, size, and time of change files, and the vault id. It can also withhold files, which looks like a device that has not synced yet.

## Limits

- Only folders are supported. A WebDAV share works if the operating system mounts it as a folder; Shale has no WebDAV client of its own.
- The change log is never compacted, so the folder grows with your history. To start over, turn sync off on every device, delete `shale-sync`, and turn it on again.
- If one change file is permanently damaged, the only way past it is to start over in the same way. No local data is lost.
- **Do not delete single directories from `shale-sync/devices`**, also not that of a device you no longer use. Its files hold changes that newer files build on, and a new device needs all of them. If one was deleted, the other devices report that they are waiting. Restore it, or start over as described above.
- Turning sync off and on again in the same folder writes a full copy of this device's data under a new device id.
- **A chat, preset, or prompt that you delete while sync is off comes back when you turn sync on again**, because the folder still contains it and nothing recorded the deletion. Delete it again afterwards.
- Finding local changes means reading all messages once. This happens only if the database was written to since the last run that found nothing, and once after each start. An idle run reads only the folder.
- Without an OS keychain (Linux without a Secret Service), the passphrase is needed again after every start.
