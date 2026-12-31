# fix-install-migration-and-header — Tasks

- [x] 1.1 Add `InstallNative` native module: fixed roots, legacy detection, copy/upgrade, Windows Start Menu/App Paths/Uninstall/Run registration, migration record, relaunch from fixed path, legacy cleanup.
- [x] 1.2 Wire packaged startup in `App.tsx` (skip development builds): migrate+quit or maintain; add native tests.
- [x] 1.3 Extend npm Windows registration with uninstall entry + Run synchronization + legacy cleanup and tests.
- [x] 1.4 Add Node-free `scripts/install.sh` and `scripts/install.ps1`; publish in release workflow; document.
- [x] 1.5 Polish HostChip/power control and replace brand glyph with real 9842 logo; add GUI regression tests.
- [x] 1.6 Bump versions, run rust/native/npm/GUI checks, archive change, release.
