/** The sizes in the download's "not enough space" error (`base_models.rs`, `check_room`), in bytes. */
export function parseNoRoom(raw: string) {
  const m = /Not enough disk space: free up ([\d.]+) GB \(([\d.]+) GB to download, ([\d.]+) GB free\)/.exec(raw);
  return m && { toFree: +m[1] * 1e9, toDownload: +m[2] * 1e9, available: +m[3] * 1e9 };
}
