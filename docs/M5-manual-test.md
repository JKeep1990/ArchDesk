# M5 — manual test script: unattended access (Windows service)

Host = the PC that gets the service (PC-A or PC-B), Controller = the other PC.
Use a release build (`build.ps1` or `cargo build --release --target x86_64-pc-windows-msvc -p archdesk`).
Logs: host `%ProgramData%\ArchDesk\ArchDesk-service.log` / `ArchDesk-helper.log` (admin),
audit `%ProgramData%\ArchDesk\public\audit.log` (readable by users, also `ArchDesk.exe --audit`).

## 0. Preparation (host, logged on, ArchDesk window open)
1. Settings > Security: type a permanent password (>= 10 chars), Apply.
2. From the controller connect normally (ID + one-time password); on the host tick
   **"Always allow this device"** and accept. This pins the controller's key. Close the session.
3. `ArchDesk.exe --trust list` shows the controller with a key.

## 1. Install (wizard: max 3 steps + 1 UAC)
1. Settings > Security > **Enable unattended access…**
   - step 1 saves the password/policies, step 2 shows the number of pinned devices (Yes),
   - step 3 asks about Ctrl+Alt+Del (SoftwareSASGeneration policy) — answer **Yes** for this test,
   - one UAC prompt. Result box: service installed and started.
   CLI alternative: `ArchDesk.exe --install-service --sas`.
2. Check: `ArchDesk.exe --service-status` → running, image in `C:\Program Files\ArchDesk\`,
   `Ctrl+Alt+Del policy: 1` (or 3), ID shown.
3. `sc qc ArchDeskSvc` → AUTO_START, LocalSystem; `sc qfailure ArchDeskSvc` → restart ×3.
4. `icacls "%ProgramData%\ArchDesk"` → only SYSTEM + Administrators; `public` also Users (read).
5. The host window now shows "service is running … this window does not go online".
6. Move/rename the portable `ArchDesk.exe` → the service keeps working (it runs from Program Files);
   `--service-status` from the moved copy still reports it.

## 2. Idle resources
Task Manager > Details, `ArchDesk.exe` (SYSTEM, session 0): CPU 0 %, memory (private working set) < 15 MB;
no `ArchDesk.exe --helper` process while nobody is connected.

## 3. Reboot → login screen
1. Reboot the host, do not log on. Within 60 s the controller connects by ID + **permanent password**:
   no dialog on the host, the login screen is visible and controllable. Type the password and log on.
2. During logon the image may stop for ≤ 2 s (helper re-attached), the session stays.
3. Audit: `attempt`, `accepted`, `active <path>` lines for the controller ID.

## 4. Lock / Ctrl+Alt+Del / Win+L / UAC
1. Controller: Keys ▾ > Ctrl+Alt+Del → host shows the security screen (SendSAS); choose Lock.
2. The lock screen is visible; unlock it remotely (Ctrl+Alt+Del again, type the password).
3. Controller: Win+L (with "Capture keys") → host locks.
4. Run `regedit` (or any admin tool) remotely → the UAC prompt is visible and clickable from the controller.
5. Tray indicator on the host: "ArchDesk: <ID> is controlling this PC" + notification balloon;
   its menu "Stop session" ends the session (audit: "disconnected by the local user").

## 5. Session changes
1. Log off the user remotely → login screen appears in the same controller session.
2. Fast user switching to another account → capture follows the new console session.
3. Connect to the host by RDP from a third PC, then disconnect RDP: the controller sees the console
   login screen and a message "user … is in a disconnected RDP session". With
   `[unattended] reconnect_rdp_to_console = true` (Settings > Security checkbox, then Enable again)
   the session is moved to the console instead.

## 6. Negative tests
1. Device not in the allow-list (third PC) with the correct permanent password → refused, no dialog (audit `refused … not a trusted device`).
2. Trusted controller with a wrong password 5× → "try again later" (backoff); 20 wrong in 24 h → suspended
   (re-running Enable on the host clears it).
3. Settings > Security > **Revoke all trusted devices** (UAC) during an active unattended session →
   the session ends within ~2 s; reconnect is refused.
4. Untick "Allow unattended sessions", Enable again → connections refused ("disabled on this PC").
5. Optional: tick "Privacy curtain", Enable again, connect: local monitors are black, the controller sees the desktop.

## 7. Uninstall
1. Settings > Security > **Disable unattended access** (UAC) or `ArchDesk.exe --uninstall-service`.
2. Check: `sc query ArchDeskSvc` → not found; `C:\Program Files\ArchDesk` and `%ProgramData%\ArchDesk` gone
   (if uninstalled from the Program Files copy: removed at the next reboot);
   `reg query HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System /v SoftwareSASGeneration`
   → previous value (normally absent).
3. The portable window goes online again with the same ID.

## Known limits of this stage
- While the service runs, the portable window does not go online (the service owns the ID); attended
  (one-time password + consent) connections to that PC and outgoing connections from it pause.
- Unattended sessions share no clipboard/files (SYSTEM context); chat is off.
- No Windows Event Log entries yet (audit file only).
