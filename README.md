# Crystal Launcher

Crystal starts and manages FINAL FANTASY XI on Windows and Linux. It can install or repair a retail client, launch characters together and keep separate display settings for each account. This build is **1.3.0 beta 7**.

## Upgrade safely

1. Close FFXI and quit earlier copies of Crystal, including the tray icon. Keep a backup of any custom addons and profiles. A second executable can still use the same saved logins.
2. On Windows, run Setup or extract the portable ZIP into its own folder and open `Crystal-Launcher.exe`. On Linux, extract the archive and run `./crystal` or run `./install.sh` for a per-user installation.
3. Open the existing profile. Keep using beta 7 after it saves your logins. Beta 6 may then show names with unavailable logins. Close it and reopen beta 7. Keep the vault and accounts in place.
4. Use **Retail PlayOnline** for retail credentials and **Private Server** for the server’s own username and password. Use a separate account entry for each private server. An ambiguous old authenticator key is kept inactive. Enter the correct setup key for the chosen login if you want automatic codes. If storage is locked, unlock it and choose **Retry and save** before quitting.

## Start playing

- Under **Settings → System**, browse to the game folder and confirm its region under **Downloads**. Keep private installations patch-locked. Back up changes made directly to game DATs before installing or repairing game files. If registration fails, check **Logs**, correct the problem and choose **Retry repair**.
- For Windower or Ashita, choose the folder containing the tool. Set **Launch with** on the account. Leave custom addons and edited scripts in place. Review **Modified** and **Protected** items before making manual changes.
- If a remembered window size conflicts with Windower, select the account under **Settings → Graphics → Display**. Try **Use Windower profile size**. For stretched fixed menus, try **Match Windower menu aspect to the window**. Both choices start off and leave the shared XML intact. Sign out of a retained session and start the game again to pick up the change.
- For XIris with ReShade, choose XIris under **Graphics wrapper & shaders** and import a trusted standard [ReShade installer](https://reshade.me/) or 32-bit DLL. Choose the preset, add its shaders and textures to the XIris folder and use **Check files**. Press **Home** in game to verify that the effects compiled and are enabled.
- **Shut down all** also reaches attached games showing errors. A second request can force pending games to close. **Close games instantly** skips the graceful step. Save work first.

## Support

Report the version, operating system, selected tool and wrapper, exact error code and steps to reproduce in the [issue tracker](https://github.com/Offset437/FFXI-Crystal-Launcher/issues). Redact personal details. Never post passwords, authenticator keys, login codes, vault files or raw crash dumps. For sensitive issues use the repository’s private reporting channel.

Crystal is an independent project. FINAL FANTASY XI and PlayOnline belong to their respective owners. See [third-party notices](THIRD_PARTY.md).
