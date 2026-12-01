import { describe, expect, it } from "vitest";

import { modDatabaseUrl } from "./mod-url";

describe("modDatabaseUrl", () => {
  it("links to the alias when the mod has one", () => {
    expect(modDatabaseUrl({ assetid: 82863, urlalias: "moonfairywren" })).toBe(
      "https://mods.vintagestory.at/moonfairywren",
    );
  });

  it("links through the asset route when the mod has no alias", () => {
    expect(modDatabaseUrl({ assetid: 82863, urlalias: null })).toBe(
      "https://mods.vintagestory.at/show/mod/82863",
    );
  });

  it("treats a blank alias as missing", () => {
    expect(modDatabaseUrl({ assetid: 7, urlalias: "" })).toBe(
      "https://mods.vintagestory.at/show/mod/7",
    );
    expect(modDatabaseUrl({ assetid: 7, urlalias: "  " })).toBe(
      "https://mods.vintagestory.at/show/mod/7",
    );
  });
});
