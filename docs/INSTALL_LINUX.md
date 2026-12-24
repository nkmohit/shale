# Installing Shale on Linux

Each release has the same set of files for `x86_64` and `aarch64`. They need glibc 2.35 or newer (Ubuntu 22.04, Debian 12). To check a download first, see [Checking a download yourself](../SECURITY.md#checking-a-download-yourself).

| File | Install |
| --- | --- |
| `.deb` | `sudo apt install ./shale-<version>-<arch>-unknown-linux-gnu.deb` |
| `.rpm` | `sudo dnf install ./shale-<version>-<arch>-unknown-linux-gnu.rpm` |
| `.flatpak` | `flatpak install --user ./shale-<version>-<arch>-unknown-linux-gnu.flatpak` |
| `.AppImage` | Make it executable and run it |
| `.tar.gz` | See [Installing the Linux Release Archive](../README.md#installing-the-linux-release-archive) |

## What Shale uses from your system

The `.deb` and `.rpm` bring these in. With the AppImage or the archive, install what is missing yourself.

- **Needed:** the Vulkan loader (`libvulkan1` on Debian and Ubuntu) and a Vulkan driver, EGL, the Wayland client libraries and fontconfig. The archive also needs `libxkbcommon` and `libxkbcommon-x11`, which the AppImage contains.
- **To keep API keys:** a Secret Service such as GNOME Keyring or KWallet.
- **For file dialogs:** `xdg-desktop-portal` with the backend of your desktop.
- **For [voice](VOICE.md):** `parecord` and `paplay` (`pulseaudio-utils`), or `arecord` and `aplay` (`alsa-utils`), and `spd-say` (`speech-dispatcher`, on Fedora `speech-dispatcher-utils`).

## Limits of the Flatpak

The Flatpak runs in a sandbox that cannot see your files or programs. Use another format if you need one of these.

- **Exports:** choose the destination with **Browse…** in **Settings → Data → Export Active Thread**, then export. A typed path or the default folder would only exist inside the sandbox, so Shale refuses it. If the file exists, you can replace it or choose another name, but not keep both.
- **Artifacts:** **Save…** does not work. Use **Copy**.
- **Usage CSV and database backup:** both are saved to the Downloads folder, so Shale refuses them.
- **Imports and attachments:** choose files with **Browse…** or the file dialog. Typed paths, and the one-click import from Claude Desktop, Cursor, VS Code and Zed, cannot read your files.
- **MCP servers:** stdio servers that need programs from your system, such as `npx`, `uvx` or `docker`, do not work. Servers over HTTP do.
- **Voice:** dictation and read-aloud are not available. The sandbox gets no access to sound, because Flatpak cannot allow playback without the microphone, and Shale could not tell there that you locked the screen.
