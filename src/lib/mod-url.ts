import type { Mod } from "./types";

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
