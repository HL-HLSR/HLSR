"use strict";

// Адреса выпусков лаунчера на GitHub. Замороженный delivery-endpoints.js 0.4.7 (lib/frozen.js)
// знает только HL-HLSR/HLSR-Releases: так устроены уже установленные лаунчеры, менять его нельзя.
// С версии-моста выпуски лежат в HL-HLSR/HLSR (решение владельца, 10.12.2026): у версии один
// выпуск v<версия> с установщиками обеих ОС, а канал каждой ОС — в служебном выпуске win-stable
// или linux-stable (launcher-channel.json у ОС называется одинаково). Обновлялка 0.4.7 проверяет у
// installer.urls только хост (isAllowedUrl), поэтому новый адрес она принимает. Адреса hlsr.pro и
// чанков — прежние. Те же значения — в crates/hlsr-delivery/src/delivery_endpoints.rs.

const { endpoints: frozen } = require("./frozen");

const LAUNCHER_RELEASES_REPO = "HL-HLSR/HLSR";
// Архив. Версия-мост выкладывается сюда в последний раз: Linux — publish-launcher-linux.js
// --bridge, Windows — вручную в прежнем виде (выпуск v<версия>, помеченный latest).
const LEGACY_RELEASES_REPO = frozen.LAUNCHER_RELEASES_REPO;
const GITHUB_RELEASE_BASE = `https://github.com/${LAUNCHER_RELEASES_REPO}/releases`;
const STABLE_TAGS = { win32: "win-stable", linux: "linux-stable" };

const fileName = (url) => url.slice(url.lastIndexOf("/") + 1);

function launcherFor(platform) {
  const base = frozen.launcherFor(platform);
  const stableTag = STABLE_TAGS[base.platform];
  const fallbackBase = `${GITHUB_RELEASE_BASE}/download/${stableTag}`;
  const releaseTag = (version) => `v${version}`;

  return {
    ...base,
    stableTag,
    fallbackBase,
    channelUrls: [base.channelUrls[0], `${fallbackBase}/${fileName(base.channelUrls[0])}`],
    latestYmlUrls: [base.latestYmlUrls[0], `${fallbackBase}/${fileName(base.latestYmlUrls[0])}`],
    feedUrls: [base.primaryBase, fallbackBase],
    releaseTag,
    installerUrls: (version, installerName) => [
      base.installerUrls(version, installerName)[0],
      `${GITHUB_RELEASE_BASE}/download/${releaseTag(version)}/${installerName}`,
    ],
  };
}

module.exports = {
  ...frozen,
  LAUNCHER_RELEASES_REPO,
  LEGACY_RELEASES_REPO,
  RELEASES_REPO: LAUNCHER_RELEASES_REPO,
  GITHUB_RELEASE_BASE,
  launcher: launcherFor(process.platform),
  launcherFor,
};
