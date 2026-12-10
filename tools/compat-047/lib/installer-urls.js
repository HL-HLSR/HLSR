"use strict";

// Адреса установщика, которые должен нести канал. Первый — основной источник 0.4.7 (hlsr.pro).
// Второй с версии-моста ведёт в HL-HLSR/HLSR (выпуск v<версия>, общий для ОС), а не в
// HL-HLSR/HLSR-Releases из delivery-endpoints.js 0.4.7 (решение владельца, 10.12.2026). Обновлялка
// 0.4.7 проверяет у installer.urls только хост (isAllowedUrl), поэтому примет и его: это правило
// и проверяется здесь её же кодом. Тот же адрес строит tools/release/node/lib/release-endpoints.js.

const RELEASES = "https://github.com/HL-HLSR/HLSR/releases";

function expectedInstallerUrls(m, platform, version, name) {
  const urls = [
    m.endpoints.launcherFor(platform).installerUrls(version, name)[0],
    `${RELEASES}/download/v${version}/${name}`,
  ];
  for (const url of urls) if (!m.channel.isAllowedUrl(url)) throw new Error(`обновлялка 0.4.7 не примет адрес ${url}`);
  return urls;
}

module.exports = { expectedInstallerUrls };
