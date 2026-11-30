<!-- okf-log branch: alvistar/log-settings -->
## 2026-11-30
* state-evidence: the LaunchAgent install, reload on a new log path and uninstall --purge were driven against the real launchd on 2026-11-30.
* The daemon log path and policy became log_* config keys with install --log and --purge: decision daemon-log-file-capped-in-place gains the two-entry plist and the delete-on-yes rule; state and state-evidence updated.
