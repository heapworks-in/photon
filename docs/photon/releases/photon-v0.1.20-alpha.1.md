Whole files in PR review with one click, an agent pre-review that looks for what breaks in production and writes like a teammate, and a navigation diagnosis that says why Java loaded nothing.

## Install

```sh
brew tap heapworks-in/photon
brew install photon
```

Already installed? `brew update && brew upgrade photon`.

Or download `Photon-aarch64.dmg` below (Apple silicon). Alpha builds aren't notarized yet: on first launch from the DMG, right-click Photon and choose **Open**. The Homebrew install handles this for you.

## What's new

### PR review

- **Whole File** on each file's header shows every line of that file with the changes in place, in one click. **Changes Only** collapses it again. The choice is per file and stays as you move between steps.
- **Agent comments read like a teammate's.** What gets posted is just the comment: short, about the code, minor points marked `nit:`. The "Logic (must fix):" label is gone from the posted text; Photon still shows severity and category beside each draft.
- **The pre-review looks for what breaks in production.** It traces a request end to end, goes through every external call's failure modes (timeouts, errors, stale data, lost responses, duplicates, partial success), and probes retries, slow dependencies, load, mixed versions during a rollout, concurrent runs and how to undo. Severity follows blast radius.
- **Checks for your kind of change, picked from the diff:** Kafka, Java and Spring, dependency upgrades, and checks for migrations, consumers, producers, API contracts, config, concurrency, scheduled jobs and more, only when the change has them.
- **A verdict.** When the pre-review finishes, Photon shows its verdict, the one thing that matters most about the change, and any questions that would change the verdict. They're never posted.

### Diagnose Code Navigation

- When Java hasn't loaded your file's module, the report now says why: still loading (with Java's progress), the build couldn't be imported (with the error from Java's own log), no build found above the file, or a stale workspace (with the folder to delete).
- New report rows: what the language server is working on, the import status and errors from its log, and the build files above the file.
