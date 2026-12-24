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
| Conversations with every branch, attachments, tool calls, token usage, and the price of a reply | API keys, MCP servers and their environment and header values |
| Conversation title, pin, folder, preset, the folder setup that a chat keeps, and whether it must stay local | Provider configurations, base URLs, and saved prices; the model, prompt, and other parameters of a chat |
| Folders with their instructions and default preset, assistant presets with their MCP server limit, the limit of deleted presets, prompt templates | "Always allow" tool permissions |
| Send mode, reduced motion, focus rings, budget settings, auto-title mode | Theme, fonts, layout, shortcut, tray, and active model |
| | Voice and web search settings, unsent drafts, ratings and their notes |
| | The sources of a reply (file names, passages, web addresses) and the choice of knowledge folders for a chat |
| | Knowledge folders and indexes, Arena sessions, local attachment paths and web addresses (only the host of an attached page is sent), prompt use counts |

The left column is an allowlist in code (`RecordKind` and `SYNCED_PREFERENCES` in `crates/shale-store/src/sync/records.rs`). Text that you paste into a chat is part of the chat, so a secret inside a message is synced, encrypted, with that message. An attachment keeps the mark that it is a web page (with its host) or comes from an MCP server, so [**Always allow** is suspended](../SECURITY.md#text-from-outside) next to it on every device. The model name of a reply is sent as it is, and a local server may use the path of its model file as that name.

## How edits merge

- **Branches never conflict.** Messages are immutable siblings, so replies written on two devices become two branches. Your visible branch moves forward only if it was continued on another device.
- **Different fields merge.** A rename on one device and a pin on another both apply.
- **The same field edited on two devices:** the later change is used on every device. The other value is kept in the `sync_conflicts` table until the chat is deleted, also if sync has been turned off since. For messages, presets, and prompt templates it is also kept as a visible copy.
- **Deletions remove only what the deleting device had seen.** If a chat was deleted on one device while another added a reply, edited a message, or renamed the chat, the whole chat stays and returns to the device that deleted it. Every device decides this from what the author of the deletion had read, never from clocks. Only a chat that lost its folder, because the folder was deleted, is not kept for that. When a chat is deleted because it was deleted on another device, a draft that you had typed in it but not sent is deleted with it, without a notice.
- **Deleting a single message or branch is not synced.** It stays on the other devices and, encrypted, in the sync folder. An edit of it elsewhere does not bring it back, but a reply below it does, and so does a restored backup or turning sync on again. To remove it everywhere, delete it on every device, or delete the whole chat.
- **A chat that was deleted and comes back** has lost what is not synced on the device that deleted it, such as ratings and the choice of knowledge folders.
- **The MCP server limit of a deleted preset stays** for the chats that used the preset. If two devices know different limits, only the servers in both are allowed.
- **Settings merge one by one.** Changing one setting sends only that setting. A window that still shows older values does not send those back.
- **Joining does not override.** Where a joining device disagrees with the existing data, the existing data is used and your version is kept as described above. If your version is an earlier state that the sync folder already contains, it is not a conflict and no copy is made. Copies are therefore made only after the whole folder has been read.
- **A reply that was cut off never replaces the finished one**, and is not kept as a copy if the finished one contains all of it.

"Later" is the time at which a device recorded the change, which is its next sync after the edit. A recorded time is always later than every change the device had already received, so clocks that disagree only affect which of two independent edits counts as the later one.

## On-disk format

```text
<folder>/shale-sync/
├── vault.json                              # vault id, KDF salt, passphrase check (plaintext)
└── devices/<device id>/<number>-<file id>.shalesync  # append-only, encrypted change files
```

- Each device adds files only below its own random id. Files are numbered from 1, written atomically, and never changed afterwards. Every name also contains a random file id, so two different files never have the same name and a file-syncing tool never has to choose between two versions.
- The key is derived with PBKDF2-HMAC-SHA256 (600,000 iterations, random salt). Only the derived key is stored, in the OS keychain under `sync:key`. The passphrase is not stored.
- Files are compressed and sealed with AES-256-GCM. The vault id, device id, file number, and file id are authenticated, so a file cannot be altered, swapped, or renamed unnoticed.
- Every file names the file before it in the same log and the newest files its author had read from other devices. A reader waits until it has read the same, so a reply is never applied before the message it answers.
- A damaged, partial, or missing file changes nothing. Files that build on it wait, all others are read, and the read is retried on the next run. While anything is waiting, Shale says so instead of reporting a complete sync, and "Last synced" keeps the time of the last complete one.
- After an hour this is shown as a problem, and the files that were waiting are applied without the missing one. If it turns up later, it is still applied, and the result is the same as if it had been there from the start. Until then no deletion made on this device counts for what is in it.
- If the newest file that this device wrote is missing from the folder, it sends nothing until it is back.
- A file written by a newer version of Shale, with content this one does not know, is treated like a damaged one until Shale is updated.
- Files start with a short hash of the vault id. A device directory of another vault, left by a device that was set up before the folder had synced, is skipped.

## Restored backups and copied databases

A database that is restored from a backup, or copied to another machine, must not continue the log it had written. Shale therefore remembers which database file owns its device id. A restored or copied file is a different one, so it takes a **new device id** when it is opened for the first time, before anything new is written. It then follows its old log like that of any other device and sends its own unsent changes under the new id.

- **What you write after the restore is new to everyone.** A message, edit, or rename made before the first sync keeps its chat, even if the chat is deleted on another device in the meantime.
- **What was already in the backup is not.** The computer that made the backup had the same content, so a deletion by anyone who has read what that computer wrote later also covers it. **Restoring a backup does not bring a deleted chat back while sync is on:** the first sync at startup deletes it again. To get it back, disconnect the sync folder (for example, rename it) before you start Shale with the restored database, turn sync off, and export the chat. In one very rare case this goes too far: more than 1,000 unsent changes go out in several files, and if the computer is lost after sending only the first ones, a deletion by somebody who had read those also deletes the unsent rest of that chat in the restored backup.
- **What is missing in it is not a deletion.** A row that is missing may have been lost to damage, so Shale reads it from the sync folder again and never deletes it on other devices. If you deleted something and the deletion was not sent before the backup was made, it comes back too.
- **Two computers can hold the same unsent message** if a database was copied and both go on. If the copy deletes the chat before it has sent that message, the chat comes back once the original sends it.
- **Later values win.** If the original computer changed the same text after the backup, its version is used. A restored text that differs and was never sent before is kept as a visible copy, because nobody can tell which of the two you want.

If a backup tool writes into the existing file, the database looks unchanged. Shale then notices the restore as soon as the folder shows a file of this device that the database does not know, or a file of another device mentions one. Until that happens the old log can branch into two. Both branches are read and nothing in either is lost, but content that was unsent when such a backup was made counts as new, so it can bring back a chat that was deleted since.

**What the folder's host can still see:** the number of devices, the number, size, and time of change files, and the vault id. It can also withhold files, which looks like a device that has not synced yet.

If Shale rescues the readable chats of a damaged database, the new database does not take part in sync until you set it up again with the same folder and passphrase. A chat that could not be rescued is then read from the folder and is not deleted elsewhere. Values kept in `sync_conflicts` are only in the damaged file. Neither a library export nor an ordinary export contains the sync setup.

## Limits

- A preset that is bound to a provider of one device keeps its model on the others but asks you there which provider to use.
- Only folders are supported. A WebDAV share works if the operating system mounts it as a folder; Shale has no WebDAV client of its own.
- The change log is never compacted, so the folder grows with your history. To start over, turn sync off on every device, delete `shale-sync`, and turn it on again.
- If one change file is permanently damaged, the devices go on without it after an hour but keep reporting it. The device that wrote it still has the content. To end the message, start over in the same way.
- If a computer is lost before its newest file was uploaded, and then restored from a backup that already knew this file, the file never arrives. All devices keep reporting it until you start over. The restored computer still has the content.
- The visible copy of a value that lost a conflict is made by the device that wrote it. If that device is gone for good, the value is only in the `sync_conflicts` table of the others.
- If a chat is renamed on two devices, the losing title does not protect the chat from a deletion that had seen the other one.
- **Do not delete single directories from `shale-sync/devices`**, also not that of a device you no longer use. Its files hold changes that newer files build on, and a new device needs all of them. If one was deleted, the other devices report that files are missing, and a new device never gets what was in them. Restore it, or start over as described above.
- Turning sync off and on again in the same folder writes a full copy of this device's data under a new device id.
- **A chat, preset, or prompt that you delete while sync is off comes back when you turn sync on again**, because the folder still contains it and nothing recorded the deletion. Delete it again afterwards.
- Finding local changes means reading all messages once. This happens only if the database was written to since the last run that found nothing, and once after each start. An idle run reads only the folder.
- Without an OS keychain (Linux without a Secret Service), the passphrase is needed again after every start.
