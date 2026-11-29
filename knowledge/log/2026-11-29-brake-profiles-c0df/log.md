<!-- okf-log branch: alvistar/brake-profiles -->
## 2026-11-29
* Load tests of balanced and packed recorded on issue 14; the playbook gains --profile and the green-is-not-no-swap trap.
* The pressure gate closes on an average over the profile's gate_close_window: single one-second dips held the queue at 26 GiB with the Mac green.
* Profiles also set the memory budget (50/75/90 %): at 50 % the queue stopped admitting with the Mac green.
* Decision brake-profiles-aim-at-the-red-zone (issue 14): the brake gets its own freeze_ratio and named profiles, balanced by default; state.md and state-evidence note the profiles and their unmeasured values.
