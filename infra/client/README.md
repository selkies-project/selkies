# Building and signing the native client

The native client is `crates/selkies-client`. It is experimental. `client.yaml` and `client-macos.yaml` under `.github/workflows` build and check it, and `scripts/ci/collect-client.sh` puts its files for Linux, Windows, and macOS into the pre-releases of `ci.yaml` and the releases of `release.yaml`, with the checksums and the provenance of the others. A system whose job failed is left out.

| System | Script | What it makes |
| --- | --- | --- |
| Linux, x86_64 and aarch64 | `infra/client/build.sh <directory>` | `selkies-client-<version>-<arch>-linux-gnu.tar.gz` and `selkies-client-<version>-<arch>.AppImage`, compiled in the builder image of the server's glibc bundle |
| Windows, x86_64 | `SELKIES_CLIENT=1 infra/windows/build.sh <directory>`, then `infra/windows/msi.sh <directory> <version>`, on Linux | `selkies-client.exe`, and the installer `selkies-client-<version>-x86_64.msi`, which asks for no administrator |
| macOS, both architectures | `infra/client/macos.sh <directory>` on a Mac | `selkies-client-<version>-macos.dmg` |
| Android, arm64 and x86_64 | `infra/client/android.sh <directory>`, with an SDK and an NDK | `selkies-client-<version>-android.apk` |
| iOS, the simulator alone | `infra/client/ios.sh <directory>` on a Mac with Xcode | `selkies-client-<version>-ios-simulator.zip` |

`SELKIES_VERSION` stamps the version and `SELKIES_CARGO_PROFILE=iterate` builds faster, for a try. Each program is proved by the script of its system under `scripts/ci/verify-client*`.

`scripts/ci/verify-client-session.sh` holds a session: a server on the same machine shows four colored fields, and the client has to show them in their places and bring a tap and typed text to them. It drives the package on an Android device or emulator that `adb` reaches, or the program for Linux. On Android the client opens the address that `adb shell setprop debug.selkies.open <address>` names, as `--connect` does elsewhere, without asking. The system lets no application set that property.

The server runs on no Mac, so there the same script plays a recording of a server to the program for macOS and to the iOS simulator, which proves the picture alone, and on the simulator that it stops and comes back with the program: `SELKIES_SESSION_REPLAY` names the recording, and the example `replay` of `crates/selkies-client-core` takes the server's place. `crates/selkies-client-core/examples/four-fields.session` is that recording, 25 KB of what a server said over WebSockets in one session of that script on Linux. To make it again, where the protocol changed:

```sh
cargo build -p selkies-client -p selkies-client-core --bin selkies-client --example replay
SELKIES_SESSION_RECORDER=target/debug/examples/replay \
    scripts/ci/verify-client-session.sh <server program> out x11 target/debug/selkies-client
cp out/session crates/selkies-client-core/examples/four-fields.session
```

It holds the server's settings, so record a server started for this and nothing else, as the script starts it.

None of them takes an address scheme or a file type: `selkies-client --register-handlers` does, when a user runs it, and the Windows installer where its box is ticked. On macOS a bundle can only declare them in its `Info.plist`, which the system acts on without asking, so there they are left out.

## Signing

Nothing is signed with an identity yet, and no key belongs in this repository. What each system asks for, and where it goes:

- **Windows** warns of a program without an Authenticode signature. The signing service takes an artifact of the run and gives it back signed, so it is a job between `windows` and `windows-check` in `client.yaml` that takes `client-windows-x86_64`, the installer with the program inside it, and uploads what returns under the same name. The fields a signature is held to, the product, the publisher, and the version, are in the program (`infra/windows/build.sh`). It needs the service's organization, project, and policy names, and its token as a secret of an environment that only the default branch reaches.
- **macOS** refuses a downloaded program that Apple has not notarized until the user allows it in the settings. It needs a membership in Apple's developer program, a *Developer ID Application* certificate with its key, and a key of App Store Connect's for `notarytool`. `infra/client/macos.sh` says where both steps go: the identity in place of the ad-hoc one, with the hardened runtime, under which the microphone needs the entitlement `com.apple.security.device.audio-input` and the camera `com.apple.security.device.camera`, and where a decoder of the user's own FFmpeg is loaded, `com.apple.security.cs.disable-library-validation`; then the notarization of the finished disk image.
- **Linux** asks for nothing. The release's checksums and build provenance cover the files as they cover the server's.
- **Android** installs no package without a signature, and takes an update only from the key that signed the version before. Its key is made once and kept for as long as the application lives. `infra/client/android.sh` makes a key for the run unless `SELKIES_ANDROID_KEYSTORE` names one, and no package with such a key goes into a pre-release or a release. The job `client-android` of both workflows signs the package again with the permanent key (`scripts/ci/sign-client-android.sh`), and leaves it out while there is none.
- **iOS** runs a program on a device only with a certificate and a provisioning profile of the same Apple membership, and gives it to others through TestFlight or the App Store. The simulator asks for neither. `infra/client/ios.sh` says what a build for a device changes.

### The permanent key for Android

Whoever holds it can replace the application on every device that has it, and once it is lost, no update installs over what people have. So its owner makes it on a computer of their own, keeps it and its password in two places outside GitHub, and does this in order:

1. In the repository's settings, make the environment `android-signing`, and let only the branch `main` and the release tags (`*.*.*`) deploy to it. GitHub makes an environment without any rule by itself the first time a job names it, so look at its rules before the next step. A required reviewer would hold every pre-release until somebody agrees.
2. Make the key. It has to be valid for longer than the application will live, and its keystore holds nothing else:

    ```sh
    keytool -genkeypair -keystore selkies-client.p12 -storetype PKCS12 -alias selkies \
        -keyalg RSA -keysize 4096 -validity 18250 -dname "CN=Selkies Client"
    ```

3. Put the SHA-256 of its certificate, 64 small letters and digits without colons, into `infra/client/android-certificate.sha256`, by a commit like any other. It is no secret, and the signing refuses every other key:

    ```sh
    keytool -list -v -keystore selkies-client.p12 | sed -n 's/.*SHA256: //p' | tr -d ':' | tr A-F a-f
    ```

4. Give the environment, not the repository, the secrets `ANDROID_KEYSTORE_BASE64` (`base64 -w0 selkies-client.p12`) and `ANDROID_KEYSTORE_PASSWORD`.
5. Name the package in [the manual](../../docs/client.md). [Obtainium](https://github.com/ImranR98/Obtainium) updates it from the releases, where Alpine's packages end in `.apk` too, so it needs the filter `selkies-client-.*-android\.apk`.
