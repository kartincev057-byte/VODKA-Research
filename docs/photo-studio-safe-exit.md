## Photo Studio and safe exit

Experimental Windows x64 build based on official VODKA v0.7.1, commit
`0585b4086b34ce767e0e2e16274ddab240ceba9a`. The usual AVX2 requirement applies.

1. Extract the complete ZIP into a separate directory. Keep your previous VODKA
   available. Point the launcher at your legally supplied game folder and your
   existing data and shader cache directories. The package contains source-built
   VODKA components and no title files.
2. In **Settings → Game**, turn on **Photo Studio capture (experimental)**.
   **Photos Folder** can point to another drive. With this field empty, the
   launcher uses the `photos` subdirectory of the selected data directory.
   **Open Photos** opens the destination. For a CLI launch use
   `LARP_PHOTO_STUDIO=1` and optionally an absolute `LARP_PHOTOS_DIR`.
3. Take a screenshot using the original control in the game's Photo Studio.
   The hook requests one subsequent title scene before overlay composition and
   frame generation, waits on its GPU submission on a worker, and writes an
   RGB PNG at the scene dimensions. HDR capture is unsupported. A busy,
   timed-out, stopped, or failed request returns an error to the game.
4. Open **F10 → Exit**. Press Enter or controller A, choose **Exit** explicitly,
   then confirm. The default is **Cancel**. F10 exit uses the existing suspend,
   save-drain and pipeline-cache path. Unsaved gameplay progress may be lost.
5. To revert, launch your previous VODKA using the original data and cache paths.

The native pause sidebar has no exit entry in this build. The capture option
defaults to disabled pending verification with the actual game. Microsoft’s
GDK binding defines a 250-byte local ID followed by a 16-bit format mask. The
game's specific runtime caller, whether it requests screenshot streams, and
its in-game gallery behavior still require verification. The PNG is available
on disk if the hook reports success. [GDK result layout](https://github.com/microsoft/XBOX-GDK-dotnet/blob/fccd82187d24384f166a0a843b2a9f9043eafc1e/src/GDK.Net/Interop/NativeTypes.Capture.cs) · [GDK screenshot timing](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xappcapture/functions/xappcapturetakescreenshot)

### In-game validation

- At Series S and 1920×1080 with DLAA and frame generation off, trigger several
  distinct scenes using keyboard and controller. Check capture time, framing,
  filters, dimensions, and absence of game UI, VODKA overlays, and cursor.
- Repeat with DLSS and frame generation and, where available, XeSS. Verify each
  file is a native game frame. Try the in-game gallery and check logs for
  follow-up stream calls or capture errors. Check whether windowed resolution
  changes affect framing. Verify explicit failure in HDR.
- Cancel and confirm F10 exit with both input devices. Confirm after a completed
  save and during a pending asynchronous save, then relaunch and verify progress,
  shader/pipeline caches and launcher recovery.
- Compare idle frametimes against v0.7.1 on the same hardware and settings.

CI checks compilation, packaging, and software tests without running the title.
The D3D12 readback test clears a WARP render target and verifies the mapped
pixels after a real fence when WARP is available on the runner. The ZIP and
its SHA-256 sidecar are accompanied by the exact source commit and build ID.
