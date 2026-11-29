<!-- okf-log branch: alvistar/brake-load-test -->
## 2026-11-29
* Brake load test run on a real Mac (issue 4): the newest job froze, `oldest` and outside processes never did; the playbook gains the script `scripts/load-test-brake.py` and three traps (fast nc/c drop, admission first, resume needs sustained swap); state-evidence records the run.
