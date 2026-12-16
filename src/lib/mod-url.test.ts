import { describe, expect, it } from "vitest";

import { modDatabaseUrl, modReleaseDownloadUrl } from "./mod-url";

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

describe("modReleaseDownloadUrl", () => {
  it("leaves absolute mainfile URLs unchanged", () => {
    expect(
      modReleaseDownloadUrl({
        filename: "ignored.zip",
        fileid: 123,
        mainfile: "https://cdn.example.com/mod.zip?dl=1",
      }),
    ).toBe("https://cdn.example.com/mod.zip?dl=1");
    expect(
      modReleaseDownloadUrl({
        filename: "ignored.zip",
        fileid: 123,
        mainfile: "http://127.0.0.1:8080/mod.zip",
      }),
    ).toBe("http://127.0.0.1:8080/mod.zip");
  });

  it("rebuilds root-relative broken mainfile URLs from fileid and filename", () => {
    expect(
      modReleaseDownloadUrl({
        filename: "ACulinaryArtillery_2.0.0-dev.33.zip",
        fileid: 147480,
        mainfile: "/download//ACulinaryArtillery_2.0.0-dev.33.zip",
      }),
    ).toBe("https://mods.vintagestory.at/download/147480/ACulinaryArtillery_2.0.0-dev.33.zip");
  });

  it("uses fileid and filename even when mainfile is empty", () => {
    expect(modReleaseDownloadUrl({ filename: "mod.zip", fileid: 42, mainfile: "" })).toBe(
      "https://mods.vintagestory.at/download/42/mod.zip",
    );
  });

  it("resolves relative mainfile values when fileid or filename is unusable", () => {
    expect(
      modReleaseDownloadUrl({ filename: "mod.zip", fileid: 0, mainfile: "/download//mod.zip" }),
    ).toBe("https://mods.vintagestory.at/download//mod.zip");
    expect(
      modReleaseDownloadUrl({
        filename: "",
        fileid: 42,
        mainfile: "/download/42/mod.zip",
      }),
    ).toBe("https://mods.vintagestory.at/download/42/mod.zip");
    expect(
      modReleaseDownloadUrl({ filename: "", fileid: 0, mainfile: "//cdn.example.com/mod.zip" }),
    ).toBe("https://cdn.example.com/mod.zip");
  });

  it("returns null for malformed or missing URLs", () => {
    expect(modReleaseDownloadUrl({ mainfile: "   ", fileid: 0, filename: "" })).toBeNull();
    expect(
      modReleaseDownloadUrl({ mainfile: "https://example.com/a b.zip", fileid: 0, filename: "" }),
    ).toBeNull();
    expect(
      modReleaseDownloadUrl({ mainfile: "/download//mod.zip", fileid: 42, filename: "../mod.zip" }),
    ).toBe("https://mods.vintagestory.at/download//mod.zip");
  });
});
