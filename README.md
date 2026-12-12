# iODD Drive Tool

Self-contained desktop tool for creating and converting virtual drive images that an iODD enclosure can mount. It is a single Rust + Slint program: no .NET, no WebView2, and no VC++ redistributable on Windows.

The tool creates **blank** images only. It does not format them. The enclosure mounts the image, and the computer that uses the virtual drive formats it afterward.

## Image types

### Current enclosures (ST400, ST300, Mini, Mini Pro)

The data partition may be NTFS, exFAT, or FAT32. The tool shows which filesystem it detected and refuses a file that the filesystem cannot store (a file of 4 GiB or larger on FAT32).

| File | Bytes | What the enclosure presents |
| --- | --- | --- |
| `.rmd` | Fixed VHD of size N, plus a 512-byte footer | Removable USB flash drive |
| `.vhd` | Fixed VHD of size N, plus a 512-byte footer | Fixed USB hard disk |
| `.ima` | Raw 1,474,560 bytes (80 cylinders, 2 heads, 18 sectors, 512-byte sectors) | Floppy |

Write protection is not a property of the file. On these enclosures it is **Mode Setting → key 5**. There is no read-only toggle in the tool.

Each folder can hold 32 items. Images are limited to 2040 GiB, the fixed-VHD ceiling. The tool does not create blank ISO images. Convert can copy an existing ISO 9660 or UDF disc into a disk image; iODD already mounts `.iso` directly as an optical disc.

### Legacy 2531 and 2541

- **2531** keeps its data partition on FAT32, so every image must stay under 4 GiB. Virtual hard disks are fixed VHD. `.rmd` removable presentation and exFAT belong to the later enclosures. A fixed `.vhd` from this tool still mounts when the file fits.
- **2541** adds NTFS, so images can pass 4 GiB. It is still the older firmware line. Treat `.rmd` and exFAT as ST300/ST400 behavior. The bytes this tool writes for `.vhd` are a spec-compliant fixed VHD.

## Hard requirements

- **Blank images only.** Creation writes zeros and, for `.vhd` and `.rmd`, a fixed VHD footer. There is no formatting step.
- **Create is one screen with three inputs:** image type, size, save folder, and file name. The extension is fixed. Floppy size is locked at 1.44 MB.
- **Convert inspects the bytes,** then offers only the conversions that image can actually take.
- **Fragmentation can be checked and repaired** without throwing the file away. Windows can move clusters with `FSCTL_MOVE_FILE`. Every platform can rewrite through a verified copy.
- **Code stays split.** `src/core/` is pure logic with no `unsafe` and no UI. `src/platform/` is allocation, volume info, fragment counts, and defrag. `ui/` plus `src/app.rs` is the Slint screen and a thin controller.
- **Style is one style.** `cargo fmt` and `cargo clippy --all-targets -- -D warnings` are the bar.
- **The Windows exe is portable.** `.cargo/config.toml` sets `-C target-feature=+crt-static` for `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`. Release builds use `opt-level = "z"`, LTO, one codegen unit, stripped symbols, and `panic = "abort"`.
- **The window does not need a GPU.** The binary links Slint's winit backend and software renderer (`backend-winit` + `renderer-software`) and selects that renderer at startup, so a VM, an RDP session, or a basic display driver still opens the window. File dialogs use `rfd` with the `xdg-portal` backend on Linux, so GTK is not a requirement.
- **Slint's desktop license.** The About dialog includes the upstream **Made with Slint** mark, and the window footer says the same.

Long disk work runs on a background thread. Progress (bytes written, percentage, cancel) is posted to the UI with `slint::invoke_from_event_loop`.

## Create

1. Pick **Flash drive (`.RMD`)**, **Hard drive (`.VHD`)**, or **Floppy (`.IMA`)**.
2. Enter a size. `K`, `M`, `G`, `T` and `KiB`/`MiB`/`GiB`/`TiB` (and the `KB`/`MB`/`GB`/`TB` spellings) are powers of 1024. Decimals are allowed. Values of at least 1 MiB round up to a whole MiB. Below 1 MiB and above 2040 GiB are rejected. The exact byte count is shown under the field. Floppy ignores the field and uses 1,474,560 bytes.
3. Choose a folder. The tool shows free space and the host filesystem (NTFS, exFAT, FAT32, APFS, ext4, and the other names it recognizes).
4. Type a file name. The extension is a fixed suffix.

The Create tab can clear a contiguous free run before writing. On an NTFS volume, **Run as admin? (faster image creation)** asks Windows to relaunch elevated and finish the image with `SetFileValidData`, zeroing the first 2 MiB and the last 64 KiB so a stale partition table cannot remain. If elevation is declined, the same click falls back to a normal zero fill. The box is forced on when the process is already elevated on NTFS, and it stays off for exFAT, FAT32, and other systems.

Create stays disabled, with a reason, when the name is empty or invalid, the size does not fit in free space, the file would be at least 4 GiB on FAT32, or the folder already has 32 items and the file is new. An existing file asks before it is overwritten.

The file is preallocated to its full size (Windows `SetFileInformationByHandle(FileAllocationInfo)` and `SetEndOfFile`, Linux `fallocate`, macOS `F_PREALLOCATE` with `F_ALLOCATECONTIG | F_ALLOCATEALL`), then filled with zeros in 8 MiB chunks. `.vhd` and `.rmd` get a 512-byte big-endian fixed VHD footer: cookie `conectix`, features `0x00000002`, version `0x00010000`, data offset `0xFFFFFFFFFFFFFFFF`, seconds since 2000-01-01 UTC, creator `win ` / `0x000A0000` / `0x5769326B`, size N, spec CHS geometry, disk type 2, a random UUID, and a one's-complement checksum. The tool syncs, renames the temp file into place, and reports `Contiguous (1 extent) ✓` or the fragment count, with a one-click contiguous rewrite when the file is fragmented.

## Convert

Load a file with the picker or paste a path. The destination folder starts as the source file's folder. Type or paste another folder, or use Browse. On Linux, Browse opens a Zenity or KDialog folder window when the XDG portal is not available, and tells you to type a path if no picker can be opened. A folder you set stays put when the source path changes. Rename and structural conversions write the new file there and leave the original in place. A same-folder rename still changes the extension in place.

Detection reads the contents, not the extension:

- VHD footer at the last 512 bytes, and a legacy 511-byte footer, including the checksum and disk type (2 fixed, 3 dynamic with a `cxsparse` header, 4 differencing).
- QCOW2 `QFI\xfb` v2 and v3, including the virtual `size`, version, and the filesystem in the first decoded sectors.
- VHDX `vhdxfile`: header, region table, metadata, and BAT.
- Sparse VMDK `KDMV` (monolithic sparse and stream-optimized) and a VMDK text descriptor with one flat or sparse extent. A fixed VHD renamed to `.vmdk` is still a VHD.
- VirtualBox VDI (`<<< Oracle VM VirtualBox Disk Image >>>`, signature `0xbeda107f`), dynamic and fixed.
- ISO 9660 `CD001` and UDF `BEA01` / `NSR02` / `NSR03`, including the volume label. A hybrid image also reports the PC partition table.
- Standard floppy sizes (160K, 180K, 320K, 360K, 720K, 1.2M, 1.44M, 2.88M, DMF) when the image is all zeros or has a BIOS parameter block.
- A 512-byte-aligned raw image, including `.img` and `.dsk`.
- Sector 0 of the decoded payload: MBR, GPT, NTFS, exFAT, FAT12/16/32, or blank.

The summary shows format, virtual size, contents, iODD role, and fragment count. Only viable actions are listed.

**Rename, no copy**

A different destination folder copies the bytes and leaves the source file in place. The same folder still renames the extension.

- Fixed VHD `.vhd` ↔ `.rmd`
- A fixed VHD renamed to `.vmdk` → `.vhd` or `.rmd`
- Raw floppy `.img` / `.vfd` / `.bif` / `.flp` → `.ima`

**New contiguous file, original kept**

- 512-byte-aligned raw image, including `.img`, not a floppy, at most 2040 GiB → fixed `.vhd` or `.rmd`
- Fixed `.vhd` / `.rmd` → raw `.dsk` without the footer
- Dynamic `.vhd` → fixed `.vhd` or `.rmd` (block bitmaps expanded, unused blocks written as zeros)
- QCOW2, sparse or single-extent VMDK, dynamic or fixed VDI, and fixed or dynamic VHDX → fixed `.vhd`, `.rmd`, or raw `.dsk`. The output is sized to the virtual disk, plus a 512-byte `conectix` footer for `.vhd` and `.rmd`. Unallocated clusters become zeros. The source file is not modified.
- ISO 9660 or UDF → `.vhd`, `.rmd`, or `.dsk` by copying the disc sectors. This does not extract files.
- A fragmented iODD image → rewrite contiguous

When a container cannot be decoded, the screen names the format and says why. That includes encrypted QCOW2, a QCOW2 backing file or external data file, extended L2 entries, a differencing VHD, VDI, or VMDK without its parent, split VMDK extents, legacy COWD, a VHDX parent or unreplayed log, and a truncated header. Those files are never copied as if the container bytes were the disk.

## Defragmentation

`src/platform/fragments.rs` counts extents:

- Windows: `FSCTL_GET_RETRIEVAL_POINTERS` on a normal read handle
- Linux: `FS_IOC_FIEMAP`
- macOS: `F_LOG2PHYS_EXT`

The Create and Convert tabs can clear a contiguous free run before writing. Both checkboxes are on by default. Convert sizes that run from the exact output length (the source length, or that length plus or minus a 512-byte VHD footer) and pins the source image so the clear never relocates the file being read. `src/core/planner.rs` is a pure planner: it searches the volume bitmap for a free run, and when none exists it plans moves that free one. Image files (`.vhd`, `.rmd`, `.ima`, `.dsk`, `.iso`, `.vmdk`, `.vhdx`, `.img`) may be parked temporarily, but every accepted plan finishes with each moved image in a single extent. Non-image files prefer one run and may be split when that is the only way to gather the space. If no plan can prove that, nothing is moved and the tab asks whether to continue anyway. After the new file is written, its fragment count is checked. A fragmented result is slid into one free run when that is safe, or consolidated with the same image rule, and the banner reports the fragment status.

`src/platform/defrag.rs` repairs a single file with the same rule:

- Windows reads `FSCTL_GET_VOLUME_BITMAP`, plans with that module, and moves clusters with `FSCTL_MOVE_FILE`. That needs a volume handle, which usually means an elevated process. If the process is not elevated, the tool says so and can relaunch itself with `runas`. It does not run `defrag.exe /X`, because consolidating free space that way can split another image.
- Linux and macOS cannot read another file's extents or move them. Pre-clear reports that, and creation still asks the OS for a contiguous allocation. When a cluster move is not available, the tool preallocates a new file, copies, fsyncs, compares every byte, and only then replaces the original. If the filesystem will not hand out a better layout, the original stays and the message says the host does not expose online block movement.

## Architecture

```
src/core/        size parser, VHD footer, QCOW2/VMDK/VDI/VHDX/ISO readers, detection, create, convert
src/platform/    preallocate, volume info, extent counts, contiguous clear, defrag
src/app.rs       Slint callbacks and the worker thread
ui/*.slint       layout, Fluent style, light and dark palette
```

`core` does not call the windowing system. `forbid(unsafe_code)` is set on that module. Platform `unsafe` is limited to the allocation and ioctl calls.

## Build

Stable Rust 1.95 or newer.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

Linux packages used by the software renderer and winit:

```bash
sudo apt install pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libfontconfig1-dev
```

Windows and macOS use the system windowing libraries. The release binary on Windows is one `.exe`. macOS release builds are separate arm64 and x86_64 `.app` bundles, each in a zip and a dmg. They are not universal.

The shipped version string is `IODD_RELEASE_VERSION` when that environment variable is set at compile time. Otherwise the binary reports `VERSION.txt`.

A release build checks GitHub shortly after startup. A newer build is downloaded, checked against `SHA256SUMS`, and offered with **Relaunch to update**. `0.0.0-dev` does not download on startup; **Check for updates** in About still reports the latest tag. The client is `ureq` with rustls and the Mozilla root bundle, so the Windows exe does not need OpenSSL or an extra DLL. The window icon is compiled in from `assets/icon.png`. Windows also embeds `assets/icon.ico` in the exe. macOS packaging builds `AppIcon.icns` into the app bundle.

## Versioning

Release versions are Chicago time, zero-padded `YYYY.MM.DD.BB`, for example `2026.12.11.01`. Git tags are `v2026.12.11.01`.

`VERSION.txt` stays `0.0.0-dev` until a tag is actually shipped. Do not bump it for a commit. `scripts/next-version` prints the next build for today in `America/Chicago` from existing `vYYYY.MM.DD.BB` tags and GitHub releases. `python3 scripts/next-version --self-test` checks the padding, the Chicago date line, and the CST/CDT fallback. `python3 scripts/next-version --from-tag v2026.12.11.01` accepts a tag only when it is already zero-padded.

## CI first

GitHub Actions compiles, tests, and uploads artifacts. A local machine is for looking at the window and for a Linux smoke test, not for producing the release binaries.

| Workflow | When | What |
| --- | --- | --- |
| `.github/workflows/ci.yml` | push to `main`, pull requests | `cargo fmt --check`, `clippy -D warnings`, `cargo test`, release build |
| `.github/workflows/release.yml` | tag `vYYYY.MM.DD.BB`, or a manual run | same checks, then publish the six artifacts |

Runners, one job each:

- Windows x64: `windows-latest` (`x86_64-pc-windows-msvc`)
- Windows ARM64: `windows-11-arm` (`aarch64-pc-windows-msvc`, CRT statically linked)
- Linux x64: `ubuntu-22.04`
- Linux ARM64: `ubuntu-22.04-arm`
- macOS ARM64: `macos-15`
- macOS x64: `macos-15-intel`

Pull-request and push CI never signs or notarizes. The macOS artifacts there are unsigned `.app` bundles in a zip and a dmg. The release workflow signs, notarizes, and staples the arm64 and x64 apps and dmgs with `Developer ID Application: BRANDON BROWNING STONE (K6N4J68LTY)`, `--options runtime --timestamp`, `notarytool submit --wait`, and `stapler`. Nested Mach-O files are signed before the `.app`. The notary zip is `ditto -c -k --keepParent`; the zip that is published is made again after the app is stapled. Certificate import is `scripts/import-apple-signing-cert.sh`, using `APPLE_CERTIFICATE_BASE64`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_APP_SPECIFIC_PASSWORD`, and `APPLE_TEAM_ID`.

Release file names:

- `iodd-drive-tool-<version>-windows-x64.exe`
- `iodd-drive-tool-<version>-windows-arm64.exe`
- `iodd-drive-tool-<version>-macos-arm64.zip` and `.dmg`
- `iodd-drive-tool-<version>-macos-x64.zip` and `.dmg`
- `iodd-drive-tool-<version>-linux-x64.tar.gz`
- `iodd-drive-tool-<version>-linux-arm64.tar.gz`

## Command line

With no arguments the program opens the window. The same binary accepts headless commands so the test harness can run without a display:

```bash
iodd-drive-tool create --kind floppy --output-dir ./out --name boot
iodd-drive-tool create --kind hard --size "1 MiB" --output-dir ./out --name disk
iodd-drive-tool inspect ./out/disk.vhd
iodd-drive-tool convert ./out/disk.vhd --op to-dsk --output-dir ./out --name disk
iodd-drive-tool convert ./out/disk.vhd --op to-dsk --output-dir ./out --name disk --no-clear-space
iodd-drive-tool fragments ./out/boot.ima
```

## Tests

Unit tests live next to the parsers in `src/core/` (size text, VHD footer and CHS vectors, checksums, the 511-byte footer, detection). `tests/images.rs` creates real files: a 1,474,560-byte `.ima`, `.vhd` and `.rmd` of N+512 bytes with a valid footer, a non-sparse check, a 9 MiB chunk-boundary image, cancellation, the 32-item folder limit, raw ↔ fixed VHD round trip, instant rename, dynamic VHD expansion, and the no-conversion cases.

`tests/regression.rs` is the place for bug reproductions. Add a `#[test]` named `regression_<topic>_<short_name>`, build the smallest inputs that failed, and assert the corrected behavior. Leave the test after the fix.

`scripts/run-test-harness.py` is what CI runs on every platform. It executes `scripts/next-version --self-test`, `cargo test` (unit, integration, and regression), then a debug build of the binary and smoke-checks create, inspect, convert, and fragment output in a temp directory. Run it locally with:

```bash
python3 scripts/run-test-harness.py
```

`scripts/next-version` uses `America/Chicago` when the platform zone database has it. If `ZoneInfo` raises `ZoneInfoNotFoundError` (stock Windows Python, which does not ship tzdata), it falls back to US Central time: UTC−6, or UTC−5 from 02:00 CST on the second Sunday in March until 02:00 CDT on the first Sunday in November. The self-test checks both the CST and CDT sides of those transitions and does not need a pip package.

## License

The application code is MIT. See `LICENSE`. The UI is built with [Slint](https://slint.dev/) under its royalty-free desktop license, and the About dialog carries the Made with Slint credit.
