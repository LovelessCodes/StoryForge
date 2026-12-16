import type { Mod } from "./types";

const MODDB_ORIGIN = "https://mods.vintagestory.at";

type ReleaseDownloadFields = {
  mainfile?: string | null;
  fileid?: number | null;
  filename?: string | null;
};

/**
 * Absolute URL for a ModDB release's zip.
 *
 * ModDB has started returning root-relative `mainfile` values such as
 * `/download//name.zip`, which reqwest rejects while building the request. When
 * the release still carries its `fileid` and `filename`, rebuild the canonical
 * absolute download URL from those; otherwise resolve the relative path against
 * ModDB. Absolute `mainfile` values are passed through unchanged.
 */
export function modReleaseDownloadUrl(release: ReleaseDownloadFields): string | null {
  const rawMainfile = release.mainfile?.trim() ?? "";
  const mainfile = /\s/.test(rawMainfile) ? "" : rawMainfile;
  if (/^[a-z][a-z\d+.-]*:\/\//i.test(mainfile)) return mainfile;

  const filename = release.filename?.trim() ?? "";
  const fileid = release.fileid;
  if (
    typeof fileid === "number" &&
    Number.isInteger(fileid) &&
    fileid > 0 &&
    filename.length > 0 &&
    !/[\\/]/.test(filename)
  ) {
    return `${MODDB_ORIGIN}/download/${fileid}/${encodeURIComponent(filename)}`;
  }

  if (!mainfile) return null;
  try {
    const url = new URL(mainfile, `${MODDB_ORIGIN}/`);
    return url.protocol === "https:" || url.protocol === "http:" ? url.toString() : null;
  } catch {
    return null;
  }
}

/**
 * Page for a mod on mods.vintagestory.at.
 *
 * ModDB routes a mod page through the mod's URL alias, or through
 * `/show/mod/<assetid>` when the mod has none. The numeric `modid` is not a
 * route, so linking to it returns 404.
 */
export function modDatabaseUrl(mod: Pick<Mod, "urlalias" | "assetid">): string {
  const alias = mod.urlalias?.trim();
  return `https://mods.vintagestory.at/${alias ? alias : `show/mod/${mod.assetid}`}`;
}
