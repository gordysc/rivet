# Open and share Rivet links

Rivet uses the `rivet://` address scheme to jump directly to a workspace, channel, message, thread, or person in the desktop app.

## Supported link formats

Every Rivet link uses canonical UUIDs and points to a destination inside one workspace:

| Target | Format |
| --- | --- |
| Workspace | `rivet://workspaces/{workspace}` |
| Channel or DM | `rivet://workspaces/{workspace}/channels/{channel}` |
| Message | `rivet://workspaces/{workspace}/channels/{channel}/messages/{message}` |
| Message with position and thread | `rivet://workspaces/{workspace}/channels/{channel}/messages/{message}?seq={seq}&thread={root}` |
| Thread | `rivet://workspaces/{workspace}/channels/{channel}/threads/{root}?seq={seq}` |
| Person | `rivet://workspaces/{workspace}/members/{member}` |

`seq` is optional and helps Rivet load history around an older message. `thread` is optional and opens the thread pane for a reply.

## Copy a link in Rivet

- **Workspace:** Open the workspace menu at the top of the sidebar and select **Copy workspace link**.
- **Channel or DM:** Right-click the conversation in the sidebar and select **Copy link**.
- **Message or reply:** Open the message actions menu and select **Copy link**.
- **Person:** Open a member profile pane and select **Copy link**.

Every copied link opens cleanly when you paste it into Rivet, a browser, or another desktop app.

## How links behave

Rivet keeps one running copy per user and profile. A second launch passes the link to the open copy, brings Rivet forward, and exits.

On Linux and Windows, **Start at login** applies to the current profile. On macOS, only the default profile can start at login.

- If Rivet starts cold from a link, it holds the link until sign-in finishes and then navigates directly.
- Rivet can open a link in the cached workspace before it connects to the server.
- If you edit a message, Rivet waits until you save or cancel before it takes you elsewhere. It keeps the most recent link.
- If a dialog is open, Rivet closes the dialog before it opens the target.
- If you are not signed in to that workspace, Rivet tells you plainly and does not contact any server.

## Security rules

Links can come from any web page or email. Rivet validates every link with strict length, character, path, and query checks before it acts.

- A `rivet://` link only navigates to places you can already see.
- A link never sends a message, joins a channel, changes a preference, or adds a server.
- Single sign-on callbacks do not use `rivet://`. Rivet uses a local loopback port (`http://127.0.0.1:<port>/...`) per RFC 8252 Section 8.1 so another local app cannot hijack the sign-in code.

## System registration

- **Linux:** The `.deb`, AppImage, and tarball packages include `dev.rivet.Rivet.desktop` with `MimeType=x-scheme-handler/rivet;` and `Exec=rivet %u`.
- **macOS:** The `.app` bundle registers the `rivet` scheme in `Contents/Info.plist` under `CFBundleURLTypes`.
- **Windows:** Rivet registers `HKCU\Software\Classes\rivet` for the current user at start. The portable zip also includes `register-rivet-scheme.ps1` to register or remove the scheme manually without administrator privileges.
