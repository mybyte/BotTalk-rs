# Windows x64 distribution

The standalone `bottalk.exe` starts the Rust server with the UI, REST API
and HTTP MCP endpoint on the same port. With no arguments the launcher
initializes a missing or empty data directory before running `serve`.
Existing stores open normally. Explicit CLI commands go straight to the
packaged server executable.

The launcher verifies the cached files against an embedded SHA-256 manifest
and extracts missing or damaged files under `%LOCALAPPDATA%\BotTalk`. The
bundled model is used for `serve`, `reembed` and `fetch-model` unless you
select another model directory using `--model-dir`, `BOTTALK_MODEL_DIR` or
`.env`. Stdio mode (`bottalk.exe mcp`) skips the model and the working
directory's `.env`.

## Rebuild from source

Use the matching BotTalk checkout on a Windows x64 machine with stable
MSVC Rust, Visual Studio 2022 C++ build tools, Windows SDK and access to
TigerKitten. Run these PowerShell commands from the checkout's `rust`
directory, with the three verified Voyage files in the default model cache.
Run `.\target\release\bottalk.exe fetch-model` after the core build if
the files are missing.

```powershell
$env:CARGO_INCREMENTAL = "0"
$env:CARGO_PROFILE_DEV_DEBUG = "0"
$env:CARGO_PROFILE_TEST_DEBUG = "0"
cargo build --locked --release --bin bottalk
& ..\packaging\windows\package.ps1
```

The script writes `bottalk.exe` and `windows-packaging.zip` to a new
release directory under `dist`. Use `Get-Help ..\packaging\windows\package.ps1
-Full` for alternative locations. `-VcCrtDir` points to the Visual Studio
x64 Microsoft.VC143.CRT redist directory. `-DirectML` selects the x64
DirectML.dll from Microsoft.AI.DirectML 1.15.4.

The script checks the SHA-256 of the [v1.0.0 packaging archive](https://github.com/mybyte/BotTalk-rs/releases/download/v1.0.0/windows-packaging.zip)
before reusing its notices and checking its DLL and model hashes. It tries
`dist/release-1.0.0/windows-packaging.zip` before downloading the file. Use
`-NoticeArchive` to specify another local copy of that exact archive.
Review and update the notices and pins when dependencies or model files
change. The output zip contains the current launcher sources, licenses and
payload manifest. Compiler versions and local paths can affect binary hashes.

To run the launcher tests after packaging, use the same local build directory.

```powershell
$env:CARGO_TARGET_DIR = (Resolve-Path .\target).Path
$env:BOTTALK_BUNDLE_MANIFEST = Join-Path $env:CARGO_TARGET_DIR "windows-packaging\windows-content.txt"
cargo test --locked --manifest-path ..\packaging\windows\Cargo.toml
```

Follow the repository's `AGENTS.md` before cleaning. Keep the release
artifacts outside `rust/target`.
