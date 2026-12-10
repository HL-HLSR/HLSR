#!/usr/bin/env node
"use strict";

// Копия scripts/publish-launcher-linux.js 0.4.7 (подпроект 6, задача 8, решение Р8): модуль канала —
// замороженная копия tools/compat-047 (lib/frozen.js), проверка и подготовка — соседние
// копии в этом каталоге; каталог по умолчанию — target/dist/linux. ПУБЛИКУЕТ В GITHUB (gh) с
// --publish: запускает только владелец, по своему "да" (ПП7). Без --publish только проверяет.
//
// Отступление от 0.4.7 (решение владельца, 10.12.2026): выпуски лежат в HL-HLSR/HLSR
// (lib/release-endpoints.js), а не в HL-HLSR/HLSR-Releases. --bridge — для версии-моста: тот же
// канал ещё раз уходит в linux-stable старого репозитория, чтобы уже установленные лаунчеры
// обновились до моста; после неё старый репозиторий архивируется.

const fs = require("fs");
const os = require("os");
const path = require("path");
const { execFileSync } = require("child_process");
const { verify } = require("./verify-launcher-release-linux");
const { CHANNEL_FILE, LATEST_YML } = require("./launcher-release-prepare-linux");
const { launcherChannel: channel } = require("./lib/frozen");
const endpoints = require("./lib/release-endpoints");
const common = require("./lib/release-common");

const REPO = endpoints.LAUNCHER_RELEASES_REPO;
const LEGACY_REPO = endpoints.LEGACY_RELEASES_REPO;
const feed = endpoints.launcherFor("linux");
const STABLE = feed.stableTag;
function gh(repo, args) { return execFileSync("gh", args.concat(["--repo", repo]), { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }); }

// Only a confirmed 404 permits creation; auth/network errors must not masquerade as absence.
function release(repo, name) {
  try { return JSON.parse(gh(repo, ["release", "view", name, "--json", "isDraft,assets"])); }
  catch (error) {
    if (/release not found|HTTP 404/i.test(String(error.stderr))) return null;
    throw error;
  }
}
const has = (found, name) => Boolean(found) && found.assets.some((asset) => asset.name === name);

// У версии один выпуск v<версия> на обе ОС. Его мог уже создать выпуск Windows: тогда он открыт, и
// в него только добавляются AppImage и latest-linux.yml (у файлов Windows другие имена).
// Подписанный launcher-channel.json сюда не кладётся: у ОС он называется одинаково и лежит в
// linux-stable / win-stable. Тег обязан уже быть в репозитории исходников (--verify-tag): он
// помечает снимок кода этой версии, а не то, что оказалось в main в минуту публикации.
function publishVersion(dir, manifest, scratch) {
  const tag = feed.releaseTag(manifest.version);
  const assets = [manifest.installer.filename, LATEST_YML];
  const existing = release(REPO, tag);
  // Чужой draft не трогаем: это выпуск Windows на полпути или упавший запуск. release-windows.yml
  // поступает так же.
  if (existing && existing.isDraft) throw new Error(`${REPO}/${tag} — draft другого запуска: проверьте его и удалите, потом повторите`);
  if (!existing) gh(REPO, ["release", "create", tag, "--verify-tag", "--draft", "--title", `HLSR ${manifest.version}`, "--notes", `HLSR ${manifest.version}`]);
  // Never overwrite published bytes: only what is missing is uploaded, the rest is compared below.
  const missing = assets.filter((name) => !has(existing, name));
  if (missing.length) gh(REPO, ["release", "upload", tag, ...missing.map((name) => path.join(dir, name))]);
  const fetched = path.join(scratch, "version");
  fs.mkdirSync(fetched);
  try {
    for (const name of assets) gh(REPO, ["release", "download", tag, "--pattern", name, "--dir", fetched]);
    for (const name of assets) {
      if (common.sha256File(path.join(dir, name)) !== common.sha256File(path.join(fetched, name)))
        throw new Error(`${name} в ${REPO}/${tag} отличается от локального`);
    }
  } catch (error) {
    // Выпуск уже открыт: загруженное этим запуском и не прошедшее сверку убирается, иначе оно
    // осталось бы на виду и закрыло повтор. Свой draft остаётся закрытым — его удаляют руками.
    if (existing) for (const name of missing) {
      try { gh(REPO, ["release", "delete-asset", tag, name, "--yes"]); }
      catch (cleanup) { error.message += `; ${name} из ${REPO}/${tag} убрать не удалось` ; }
    }
    throw error;
  }
  if (!existing) gh(REPO, ["release", "edit", tag, "--draft=false"]);
  return tag;
}

// Служебный выпуск linux-stable: канал, latest-linux.yml и AppImage рядом. Отсюда лаунчер берёт
// обновление, когда hlsr.pro недоступен.
async function publishStable(repo, dir, manifest, scratch) {
  const installer = manifest.installer.filename;
  const work = fs.mkdtempSync(path.join(scratch, "stable-"));
  const stable = release(repo, STABLE);
  if (has(stable, CHANNEL_FILE)) {
    const previousChannel = path.join(work, "previous-channel");
    fs.mkdirSync(previousChannel);
    gh(repo, ["release", "download", STABLE, "--pattern", CHANNEL_FILE, "--dir", previousChannel]);
    const previous = JSON.parse(fs.readFileSync(path.join(previousChannel, CHANNEL_FILE), "utf8"));
    const verdict = channel.check(previous, { platform: "linux" });
    if (!verdict.ok) throw new Error(`Текущий ${repo}/${STABLE} не прошёл проверку подписи`);
    if (channel.compareSemver(previous.version, manifest.version) > 0)
      throw new Error(`Нельзя заменить ${repo}/${STABLE} более старой версией`);
  }
  if (!stable) gh(repo, ["release", "create", STABLE, "--draft", "--latest=false", "--title", "HLSR Linux stable", "--notes", "Linux update channel; Windows is in win-stable."]);
  // Upload the installer first. Never overwrite an existing version with different bytes.
  if (has(stable, installer)) {
    const previous = path.join(work, "installer");
    fs.mkdirSync(previous);
    gh(repo, ["release", "download", STABLE, "--pattern", installer, "--dir", previous]);
    if (common.sha256File(path.join(previous, installer)) !== manifest.installer.sha256)
      throw new Error(`${repo}/${STABLE} содержит другой AppImage той же версии`);
  } else gh(repo, ["release", "upload", STABLE, path.join(dir, installer)]);
  gh(repo, ["release", "upload", STABLE, path.join(dir, LATEST_YML), "--clobber"]);
  gh(repo, ["release", "upload", STABLE, path.join(dir, CHANNEL_FILE), "--clobber"]);
  const verified = path.join(work, "verified");
  fs.mkdirSync(verified);
  for (const name of [installer, LATEST_YML, CHANNEL_FILE]) gh(repo, ["release", "download", STABLE, "--pattern", name, "--dir", verified]);
  await verify(verified);
  gh(repo, ["release", "edit", STABLE, "--draft=false", "--latest=false"]);
}

async function main() {
  const unknown = process.argv.slice(2).filter((arg) => arg.startsWith("--") && !["--publish", "--bridge"].includes(arg));
  if (unknown.length) throw new Error(`Незнакомый аргумент: ${unknown.join(", ")}`);
  const dir = path.resolve(process.argv.slice(2).find((arg) => !arg.startsWith("--")) || path.join(common.REPO_ROOT, "target", "dist", "linux"));
  const manifest = await verify(dir);
  const bridge = process.argv.includes("--bridge");
  const also = bridge ? ` и ${LEGACY_REPO}/${STABLE} (версия-мост)` : "";
  if (!process.argv.includes("--publish")) {
    console.log(`Проверено. Публикация с --publish добавит AppImage в ${REPO}/${feed.releaseTag(manifest.version)} и обновит ${REPO}/${STABLE}${also}; файлы Windows не изменятся.`);
    return;
  }
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "hlsr-release-verify-"));
  try {
    const tag = publishVersion(dir, manifest, scratch);
    await publishStable(REPO, dir, manifest, scratch);
    if (bridge) await publishStable(LEGACY_REPO, dir, manifest, scratch);
    console.log(`Опубликован ${REPO}/${tag}; ${STABLE} проверен${also}. Файлы Windows не изменены.`);
  } finally { fs.rmSync(scratch, { recursive: true, force: true }); }
}
main().catch((error) => { console.error(error.message); process.exitCode = 1; });
