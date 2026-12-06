The Call Hierarchy panel shows Java's progress while it imports your project.

## Install

```sh
brew tap heapworks-in/photon
brew install photon
```

Already installed? `brew update && brew upgrade photon`.

Or download `Photon-aarch64.dmg` below (Apple silicon). Alpha builds aren't notarized yet: on first launch from the DMG, right-click Photon and choose **Open**. The Homebrew install handles this for you.

## What's new

### Call hierarchy

- **Java is loading the project.** While Java is still importing your build, the panel says so, with what it's doing and how far along it is ("Importing projects in workspace · 45%"), updated as it goes. Before, it showed "Java hasn't loaded this file's module" during the import.
- When the import finishes, the panel traces the function by itself; there's no need to press ⌘K ⌘H again.
