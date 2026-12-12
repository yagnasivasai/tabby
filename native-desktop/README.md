# Tabby native desktop

The Windows prototype uses GPUI Kit 0.13.0, GPUI Component 0.13.0, and the Kit's single GPUI engine, `gpui-pre` 0.3.16. The Kit selects the Direct3D 11 Windows backend. Its `application()` function constructs the native platform application and `open_window()` wraps the workspace in the Kit's `Root`.

`tabby-terminal-core` owns ConPTY, the VT parser and 25,000-line scrollback. `tabby-desktop` embeds it through a path dependency. The existing addon in `tabby-terminal/native` also uses this same crate so both clients can be compared during migration. The native executable has a separate Cargo dependency graph with no Node, N-API, WebView2, or browser runtime.

## Run on Windows

Use the x64 Windows MSVC Rust toolchain, Visual Studio C++ build tools, and a Windows SDK.

```powershell
cargo build --release --locked --manifest-path native-desktop/Cargo.toml -p tabby-desktop
& native-desktop/target/release/tabby-desktop.exe
& native-desktop/target/release/tabby-desktop.exe --split
# Validate the ConPTY-to-GPUI paint path and then exit.
& native-desktop/target/release/tabby-desktop.exe --smoke
```

The app uses Tabby's dark styling and default terminal colors. The shared top strip includes numbered tabs, controls, and the thin window caption. Splits are arranged inside the current tab. The terminal uses the bundled Source Code Pro font. Session tabs use embedded icons, and the Windows executable contains the original Tabby application icon. Set a profile's `color_scheme` to override its terminal palette.

The app opens Command Prompt. Drag over visible cells to select, then use **Ctrl+Shift+C** to copy or **Ctrl+Shift+V** to paste. **Ctrl+F** opens floating scrollback search. Enter goes to the newest matching row and Escape returns focus to the terminal. The wheel scrolls history. The optional split starts two independent shells inside one workspace tab. **Ctrl+Shift+Q** quits.

## Workspace and connection profiles

Use the shared tab strip to add, close, or reorder tabs. The split controls divide the focused pane inside the current tab. **Ctrl+Shift+T**, **Ctrl+Shift+D**, and **Ctrl+Alt+Shift+D** perform the same operations. Use the terminal icon beside **+** to launch Command Prompt, Windows PowerShell, installed PowerShell 7 or Git Bash, and saved hosts. The **Split right** and **Split down** submenus let you choose a different shell for the new pane. Click **×** in the pane’s bottom status bar or press **Ctrl+Alt+Shift+W** to close that pane. Closing the last pane closes its tab. Drag open space in the tab strip to move the window. **Ctrl+Shift+P** opens **Connections**, and **Esc** closes it. The status bar shows the current profile, grid dimensions, and UTF-8 encoding. In a connected SSH pane, the floating folder icon at the top right toggles SFTP. The toolbar chevron lists all open tabs.

```powershell
cargo run --locked --manifest-path native-desktop/Cargo.toml -p tabby-desktop -- --profiles profiles.toml --workspace layout.json
```

**Ctrl+Shift+S** saves the dock layout to the path passed to `--workspace`. Launch with the same file to restore the split geometry, tab order, and selected tabs. Restoring starts new sessions using the saved profile IDs. The layout file stores profile IDs and geometry. It does not store process state, credentials, or scrollback.

Pass a TOML or YAML file to `--profiles`. Valid edits become available in the drawer and new tabs. An invalid edit displays an error and retains the last valid profiles. Existing sessions keep their launch configuration.

```toml
default_profile = "local"

[[profiles]]
id = "local"
name = "Command Prompt"
[profiles.transport]
type = "local"
command = "cmd.exe"
args = ["/d"]

[[profiles]]
id = "ssh"
name = "SSH"
[profiles.transport]
type = "ssh"
host = "host.example"
user = "user"
port = 22
# Replace the illustrative fingerprint with the server's verified fingerprint.
host_key_sha256 = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
identity_file = "keys/id_ed25519"

[[profiles.transport.local_forwards]]
listen_port = 8080
target_host = "127.0.0.1"
target_port = 80

[[profiles.transport.remote_forwards]]
listen_port = 9080
target_port = 8000

[[profiles]]
id = "telnet"
name = "Telnet"
[profiles.transport]
type = "telnet"
host = "127.0.0.1"
port = 2323

[[profiles]]
id = "serial"
name = "Serial"
[profiles.transport]
type = "serial"
port = "COM3"
baud_rate = 115200
```

Local profiles can set `cwd` and `env`. All profiles can set `scrollback` (up to 25,000) and `color_scheme`, a path relative to the profiles file. The color importer accepts a Tabby JSON or YAML scheme with `foreground`, `background`, 16 `colors`, and an optional `cursor`, using `#RRGGBB` values.

Open **Connections > Add connection > SSH login** to save a host, port, username, and verification settings. **Edit login** updates saved connection settings. **Remove login** removes the managed profile and its saved credential after confirmation. Managed logins are stored in `%LOCALAPPDATA%/Tabby Native/ssh-logins.toml`. Profiles loaded with `--profiles` remain separate.

For password logins, leave the private key and agent options empty. The app asks after it verifies the server. Select **Save in Windows Credential Manager** to reuse a password or encrypted-key passphrase after successful authentication. Use **Forget saved password** or **Forget key passphrase** in Profiles to clear it. For password followed by keyboard-interactive, enable both **Keyboard-interactive** and **Send a password first**. The save option applies to passwords and private-key passphrases.

**Import Tabby SSH logins** reads connection settings from original Tabby's `config.yaml`. It carries over compatible authentication settings, SHA256 host fingerprints, and loopback forwards. Import skips configurations that need unsupported routing or cannot establish host trust. Existing managed logins are preserved. Enter any passwords you wish to save when first connecting.

**Connections > Add connection > EC2 SSH login** creates a native key-pair profile. Ubuntu is the default. **Ubuntu**, **Amazon Linux**, and **Debian** select `ubuntu`, `ec2-user`, and `admin` respectively. Enter a reachable DNS name or IP and select the private key. The optional passphrase is stored in Windows Credential Manager. **Advanced** lets you select an existing SSH jump profile or use an OpenSSH known_hosts file. The default, **Trust on First Use**, records the first host key for each host and port in Tabby's per-user trust store and rejects changes.

Existing profiles configured with `ec2_instance_connect` continue to use native IAM authentication. The key-pair form creates ordinary SSH profiles.

For a live check on an authorized instance, set `TABBY_EC2_INSTANCE_ID`, `TABBY_EC2_REGION`, `TABBY_EC2_HOST`, `TABBY_EC2_USER`, and either `TABBY_EC2_HOST_FINGERPRINT` or `TABBY_EC2_KNOWN_HOSTS`. Optionally set `TABBY_EC2_AWS_PROFILE` and `TABBY_EC2_AVAILABILITY_ZONE`. Run:

```powershell
cargo test --manifest-path native-desktop/Cargo.toml -p tabby-terminal-core --features ssh live_ec2_instance_connect -- --ignored
```

**Profiles â†’ Import OpenSSH config** imports concrete `Host` aliases, including wildcard defaults, top-level `Include`, `HostName`, `User`, `Port`, one `IdentityFile`, and a single `UserKnownHostsFile`. `ProxyJump` accepts comma-separated aliases and `user@host:port` entries, including bracketed IPv6. Nested jump chains are resolved in order. Each hop still verifies its own host key. Existing managed profiles are preserved.

OpenSSH import evaluates `Match all`, `host`, `originalhost`, `user`, `localuser`, and `final`, with negation and comma-separated patterns. Criteria such as `exec` and `localnetwork` and conditional `Include` require manual translation. Imported `ProxyCommand` supports quoted arguments and `%h`, `%p`, `%r`, `%n`, and `%%`. Tabby preserves shell expressions and asks before saving them. On connection it runs them with `cmd.exe` on Windows or `/bin/sh` on Unix. Shell syntax must suit the platform.

SSH runs in process using `russh`. Configure a verified `host_key_sha256` fingerprint or point `known_hosts` at an existing OpenSSH file. Paths are relative to the profiles file unless absolute. Imported files are read at connection time. Matching supports hashed hosts, pattern lists, and `[hostname]:port` entries. Unknown, changed, and revoked keys are rejected before authentication. OpenSSH `@cert-authority` entries enable host certificate negotiation. The certificate must be signed by the configured CA, be currently valid, name the destination in its principals, and contain no unsupported critical options.

Choose `identity_file`, `password_prompt = true`, `password_env`, `agent = true`, or `keyboard_interactive = true`. For encrypted identity files, set `passphrase_env` to the name of an environment variable. On Windows, agent authentication uses the OpenSSH agent pipe by default and accepts a named pipe in `SSH_AUTH_SOCK`. Load your key with `ssh-add` before opening the tab, or set `agent = true` and `pageant = true` to use Pageant. Keyboard-interactive can follow another method, such as an agent key followed by a one-time code. Tabby displays the server's challenges in the tab and masks fields marked as secret.

```toml
[[profiles]]
id = "ssh-agent"
name = "SSH with agent and MFA"
[profiles.transport]
type = "ssh"
host = "server.example"
user = "dev"
known_hosts = 'C:\Users\YourName\.ssh\known_hosts'
agent = true
keyboard_interactive = true
socks_ports = [1080]
```

Local forwards and SOCKS5 listeners bind to client IPv4 loopback. Reverse forwards request a server loopback listener and connect to the specified client loopback destination port. SOCKS5 supports unauthenticated TCP CONNECT for IPv4, IPv6, and DNS names. The server resolves DNS names, for example when a client uses `socks5h://127.0.0.1:1080`. UDP and SOCKS BIND are unsupported. The forward listeners close with the SSH connection.

### SSH routes and session options

Add these settings under a destination's `[profiles.transport]` in `profiles.toml`. Each ID in `jump_hosts` must refer to an SSH profile with its own username, credentials, and host verification. List the hops in order from the client toward the destination. Put the outbound proxy on the destination profile. It tunnels to the first jump host, or to the destination for a direct connection. **Edit login** also accepts jump profile IDs and proxy URLs.

```toml
jump_hosts = ["bastion", "inner-bastion"]
outbound_proxy = { kind = "http_connect", host = "proxy.example", port = 8080 }
reuse_session = true
agent_forward = false
```

Use `kind = "socks5"` for SOCKS5. Both proxies resolve destination names. To enable HTTP Basic or SOCKS5 username/password authentication, set both `username` and `password_env` on `outbound_proxy`. The password is read from the specified environment variable and is sent to the configured proxy over its TCP connection.

```toml
outbound_proxy = { kind = "socks5", host = "proxy.example", port = 1080, username = "dev", password_env = "TABBY_PROXY_PASSWORD" }
```

For a local ProxyCommand helper, use `proxy_command` instead of `outbound_proxy`. Configure an absolute path to a trusted executable and its arguments in the profile file. On Windows, use an `.exe`. Tabby invokes the executable directly and uses its stdin and stdout for the SSH tunnel. Each argument expands `%h` to the host, `%p` to the port, `%r` to the username, and `%%` to a literal percent sign. With jump hosts configured, those placeholders describe the first jump.

```toml
proxy_command = { program = 'C:\Tools\nc.exe', args = ["%h", "%p"] }
```

 `reuse_session` shares an active SSH transport among sessions with identical profile and route settings. Shells retain separate PTYs.

Set `agent_forward = true` only for servers you trust to request signatures from your local agent. The forwarding channel permits identity listing, signing, and the OpenSSH session-binding extension. Pageant can be selected with `pageant = true` when agent authentication is configured.

For X11, run a local X server that accepts TCP on loopback and configure its MIT cookie with an environment variable. Native Tabby gives the remote side a fresh cookie and substitutes the local cookie after validating the forwarded X11 setup.

```toml
x11 = { port = 6000, screen = 0, cookie_env = "TABBY_X11_COOKIE" }
login_script = [
  { expect = "ready>", send = "pwd" },
  { expect = "workspace [0-9]+>", regex = true, send = "ls" },
]
```

The X11 environment variable takes 32 hexadecimal digits. Login scripts run per shell, have a 60-second matching window, and send a newline after each step. An empty `expect` sends immediately. Scripts are profile data. Keep passwords and passphrases in the credential store.

Click the floating folder icon in a connected SSH pane to browse with breadcrumbs, edit the remote path, or filter by filename. Hover over a row for actions and file metadata, or right-click to open its context menu. Drag the left edge of the drawer to resize it. Upload multiple files or folders using the picker or drop them into the panel once the remote folder is ready. On Windows you can also copy the items in Explorer and click **Upload copied files**. Download a file or an entire folder, create folders, rename entries, and confirm before deleting files or directory trees. Transfers preserve existing destination files. A failed batch can leave newly created files or folders. Folder download skips symbolic links and special files. Folder upload rejects symbolic links and Windows reparse points.

When the remote shell emits OSC 7 directory reports, SFTP follows its working directory. Click **Following shell** to pause sync while browsing elsewhere and **Follow shell** to resume. While copying, the panel shows the current path, bytes copied and file size when known, average speed, completed file count, and total bytes copied.

Right-click an entry for download, rename, delete, and **Copy remote path**. Trusted Rust extensions compiled into the desktop app can register an entry-specific provider during app initialization with `sftp_menu::register_sftp_menu_hook`. The provider receives the directory, path, name, and entry type and returns `SftpMenuAction` items. Existing JavaScript plugins need a Rust port.

On Windows, drag the name of a remote file or folder toward File Explorer. Tabby downloads it to a temporary location first. Keep holding the mouse button until Windows starts the drag. If you release during the transfer, drag the same row again once Tabby says the download is ready. To batch items, right-click each one and choose **Prepare for Explorer drag**, then drag the **Drag prepared items to Explorer** handle. **Copy** also lets you paste the prepared items into Explorer. **Clear** removes the staged copies.

The opt-in Windows GUI smoke test opens the native SFTP panel, submits a Windows Shell data object through the appâ€™s OLE drop target, and checks the uploaded bytes on a loopback SFTP server.

```powershell
cargo test --manifest-path native-desktop/Cargo.toml -p tabby-desktop windows_sftp_drop_reaches_loopback_server -- --ignored
```

To run the same test with a real Explorer drag, set `$env:TABBY_SFTP_EXPLORER_DROP = '1'` before running the command. Open the printed fixture path in File Explorer and drag `drop.txt` and `drop folder` into **Tabby SFTP Explorer Drop Test**. The test reports each remote path separately and checks the top-level and nested files byte-for-byte against the local fixture server.

Folder deletion plans the tree before removing entries, skips symbolic-link traversal, and removes directories after their contents. It is limited to 4,096 entries and 64 levels per operation. If the server disconnects or rejects part of the deletion, entries already removed stay deleted.

When a session exits or fails to start, **Reconnect** starts a new session in that tab using its original profile. Reconnecting an SSH tab closes its previous connection and forwards.

The Rust Telnet client handles terminal-type and window-size negotiation. The serial transport currently opens a configured port in raw 8N1 mode.

### Remaining desktop parity

| Existing Tabby area | Native work remaining |
| --- | --- |
| Workspace | Automatic layout recovery, restoring live terminal state, window persistence, tab context menus and command palette |
| Settings and themes | Full preference and profile editor, application theme mapping, keybinding management, and legacy config import |
| Terminal | Full IME, selection and search parity, accessibility and mouse handling, links, file-transfer escape protocols, and fullscreen compatibility |
| Remote and serial | Additional OpenSSH Match criteria, proxy authentication schemes, serial device discovery and line settings, and broader interoperability testing |
| Platform integration | Global hotkeys, tray, shell registration, startup integration, distribution, signing and updates |
| Extensions | Plugin host, permission model, plugin manager, community catalog and built-in plugin migrations |

`TerminalElement` takes a visible snapshot during prepaint and groups adjacent background fills and same-style ASCII text spans. GPUI shapes text using its platform text system. Wide glyphs and combining marks start at their grid column, with fallback selection delegated to the text system. The prototype draws block, beam, and underline cursors. Search is case-insensitive and line-based. Cross-line search, persistent selection while output moves, IME composition, complete grapheme and ligature fidelity, mouse reporting, and clipboard compatibility across full-screen apps need parity tests.

## Concurrency and measurement

The blocking PTY reader and writer have separate threads. The reader parses into the Rust grid and posts to a capacity-one async channel. The GPUI entity wakes through `cx.spawn` and coalesces subsequent wakeups over roughly one 120 Hz frame interval. Prepaint uses a nonblocking grid lock and can reuse the last snapshot. Shaping and paint happen after that lock is released. Resize and history search execute on the background executor. This is a bounded-wakeup design; a Windows presentation trace is needed to determine frame pacing.

```powershell
cargo tree --locked --manifest-path native-desktop/Cargo.toml --target x86_64-pc-windows-msvc -p tabby-desktop -i gpui-pre
cargo run --release --locked --manifest-path native-desktop/Cargo.toml -p tabby-terminal-core --example burst
```

The pure Rust burst fixture emits 250,000 colored log lines under ConPTY and stops when the VT snapshot includes the final marker. It checks that the scrollback ring holds 25,000 rows. It measures core drain time, bytes, reads, and parser time. For a comparison with the earlier interactive Electron result, run an equivalent producer with echo probes in both hosts and keep terminal geometry, machine, refresh rate, and build profile fixed.

One Windows release run reached the final marker in 5.94 s and retained 25,000 rows. The reader spent 5.09 s inside pipe reads, including time waiting for the producer, 795 ms parsing, and 7.7 ms waiting for the grid lock. This run used the Rust producer without key probes. It points toward tracing producer writes and ConPTY delivery before changing the grid lock or LTO settings.

## Delivery milestones

| Milestone | Work | Acceptance |
| --- | --- | --- |
| 1. Native shell | Build and smoke-test a Win32 window, local ConPTY shell, DockArea splits, resize, copy/paste, and search. Add physical keyboard and rendering traces for typing during a burst. | Local shell commands run in either pane. Final marker arrives and scrollback stays at 25,000 rows. p95 key-to-scheduled-paint stays below 16 ms during the burst. |
| 1a. Throughput and footprint | Instrument blocked PTY reads, parser time, snapshot contention, and GPUI submission separately. Compare the current lock with a background snapshot publisher and thin LTO with LTO disabled, changing one variable per run. | Match or beat the prior 2.69 s interactive xterm drain on the same workload and machine. Target p95 below 8.33 ms on a verified 120 Hz display. Target under 45 MB idle private working set after one shell settles and under 150 ms from cold process launch to the first usable prompt. Report individual runs and the median. |
| 2. Workspace | Add commands for new tabs and arbitrary splits, layout persistence, profile drawer, Tabby color import into `Theme`, and validated TOML/YAML hot reload. | Tab order, split geometry, profile and theme choices survive restart. Invalid edits retain the last valid config. Re-run latency, startup, and memory tests with multiple panes. |
| 3. Remote and extensions | Extend the SSH, SFTP, Telnet, and serial implementations with the remaining authentication, file management, and device settings. Add a documented Lua or Wasm extension interface. | Test connect, resize, disconnect, and reconnect with a local fixture for each transport. Verify per-session cleanup, explicit plugin permissions, and bounded background work. |

For the latency gate, timestamp real injected key events, correlate the echo in the VT grid with the submitted GPUI frame, and use Windows presentation timing to verify when that frame reaches the display. Keep the key-to-frame and key-to-display metrics separate. For startup and memory, measure a release executable with one default shell and record the machine, Windows version, and shell profile.
