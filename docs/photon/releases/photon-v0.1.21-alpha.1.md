Diagnose Code Navigation finds out why Java couldn't load your build, on its own.

## Install

```sh
brew tap heapworks-in/photon
brew install photon
```

Already installed? `brew update && brew upgrade photon`.

Or download `Photon-aarch64.dmg` below (Apple silicon). Alpha builds aren't notarized yet: on first launch from the DMG, right-click Photon and choose **Open**. The Homebrew install handles this for you.

## What's new

### Diagnose Code Navigation

- **The cause, not just the headline.** Each error from Java's log comes with the line that says why ("Caused by: …"), so "error connecting to the Gradle build" now shows what it couldn't connect to.
- **Your project's Gradle, checked by Photon.** The report shows which Gradle the project's wrapper wants and from where, whether it's already downloaded, and, when it isn't, whether the download host can be reached. It lists proxy and repository settings in `~/.gradle/gradle.properties` by name only, never their values, and the Java versions installed.
- **Clearer verdicts.** "Java can't download the project's Gradle" (connect to the network or VPN that reaches it), "The project's Gradle isn't downloaded yet" (run `./gradlew --version` once, then Try Again), and "Java couldn't import the build" whenever none of your modules loaded and Java's log has an import error.
