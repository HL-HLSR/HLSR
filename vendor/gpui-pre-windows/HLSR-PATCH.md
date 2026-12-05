# gpui-pre-windows 0.3.13 — локальный патч HLSR

Копия пакета `gpui-pre-windows` 0.3.13 с crates.io (Zed `gpui_windows`, снимок zed@125ca86) с шестью
правками: снимок подложки стекла темы Liquid Glass, такт кадров по монитору окна, кернинг текста, цветные
эмодзи COLR v1, цвета по профилю монитора и откаты инициализации DirectWrite. Подключается из
корневого `Cargo.toml` (`[patch.crates-io]`); в workspace не входит (`exclude = ["vendor"]`),
поэтому clippy и тесты workspace его не трогают. Исходная копия — отдельный коммит без правок, дифф
каждой правки — свои коммиты после него.

## Зачем

`backdrop-filter` 0.4.9 размывает всё, что лежит под блоком: кадр игры, затемнения, содержимое
страницы, окна ниже. В GPUI снимка окна нет (`render_to_image` есть только под `test-support` и
рисует весь кадр — со стеклом поверх). Лаунчер собирал подложку из известных слоёв, без содержимого
страницы (`docs/gpui/reports/liquid.md`, «Не совпадает», п. 1).

## Что сделано (все места помечены `HLSR:`)

- `src/backdrop.rs` (новый, публичный модуль `gpui_windows::backdrop`):
  - `MARKER` — цвет метки: прозрачный чёрный с опознавательными тоном и насыщенностью. Блок стекла
    ставит её первой тенью (`BoxShadow` без размытия и сдвига): тень ложится во всю коробку блока
    и ничего не рисует;
  - `cuts(scene, w, h)` — метки кадра в порядке отрисовки (`Scene::batches`): индекс тени-метки,
    сколько прямоугольников нарисовано до неё, коробка (`shape_bounds`) и целые пиксели снимка
    (коробка ∩ маска ∩ цель);
  - `Capture { shape, rect, bgra }`, `latest(hwnd)` — последние снимки окна; `publish` кладёт
    новые и у неизменившихся оставляет прежние байты (тот же `Arc`, потребитель сравнивает по
    указателю), `forget` — при закрытии окна;
  - `PACE` = 4 мс — не чаще раза в столько (поспевает за мониторами до 240+ Гц, не обгоняя чтение
    прошлой копии).
- `src/directx_renderer.rs`:
  - `render(…, backdrop)`: в каждом кадре с метками непрозрачный проход (`draw_opaque_quads`, он
    рисует все непрозрачные прямоугольники кадра заранее, с записью глубины) делится по меткам:
    до первой метки — прямоугольники, нарисованные раньше неё, после метки — следующие. Пачка теней
    с меткой делится на «до» и «после». Если подошёл срок (`backdrop` = `true` у `draw`, прошло
    `PACE`, прошлые копии прочитаны), перед меткой место блока копируется из цели отрисовки
    (`CopySubresourceRegion`) в текстуру для чтения (`D3D11_USAGE_STAGING`; текстуры прошлого
    снимка берутся снова, если размер тот же, остальные отпускаются).
    Деление идёт и без копии, чтобы кадры со снимком и без него рисовались одинаково; копия не
    вышла — ошибка в журнал, кадр рисуется и показывается дальше;
  - `collect_backdrop()`: `Map` последней копии с `D3D11_MAP_FLAG_DO_NOT_WAIT`; видеокарта ещё не
    дошла (`DXGI_ERROR_WAS_STILL_DRAWING`) — снова на следующем кадре; дошла — все копии
    читаются (они идут по порядку) и выкладываются в `latest`; `true` — снимки изменились;
  - `OpaqueQuadPipeline::draw` и `draw_opaque_quads` берут диапазон прямоугольников, а не их число;
  - потеря устройства сбрасывает копии; `Drop` — `forget(hwnd)`;
  - `render_to_image` (`test-support`) — без копий, с тем же делением.
- `src/events.rs`, `draw_window` (каждый vsync): сначала `collect_backdrop()`; снимки изменились —
  кадр рисуется целиком (`force_render`), чтобы стекло взяло новые. Неизменившиеся снимки кадра не
  просят, поэтому покой остаётся покоем.
- `src/gpui_windows.rs`: `pub mod backdrop`.
- `src/shaders.hlsl`, `src/directx_renderer.rs`, `build.rs`:
  - `polychrome_sprite_vertex` / `polychrome_sprite_fragment` зажимают UV в пределах центров
    крайних текселей тайла (`tile_uv_bounds`), устраняя протекание соседних тайлов полихромного
    атласа при билинейном растягивании `Radial`;
  - `quad_vertex` / `quad_fragment`: запас `0.5 px` на растеризацию фигурных квадов (`is_shaped`)
    и точная формула `inner_sdf = -(outer_sdf + reduced_border.x)` для равной рамки в углах
    устраняют «съедание» нижней рамки и ступеньки на скруглённых кнопках при дробном скролле;
  - `shadow_vertex`: аналогичный запас `0.5 px` для внутренних теней и теней без размытия
    (`inset != 0 || blur_radius == 0`, которыми рисуется `ring()` у модалок, меню и тостов);
  - финальный проход `WindowCornerMaskPipeline` (`window_corner_mask_vertex` /
    `window_corner_mask_fragment`) рисует сглаженную альфа-маску `saturate(0.5 - distance)` по 4
    углам окна в DirectComposition без 1-битного `SetWindowRgn`;
- `src/window.rs`, `src/events.rs`:
  - безрамочное неизменяемое окно (`hide_title_bar && !params.is_resizable`) создаётся со стилем
    `WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX` и `WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP` —
    без автоматического `WS_CAPTION`/`WS_EX_WINDOWEDGE`, поэтому DWM не рисует 2 px чёрную полосу
    сверху и прямоугольную тень с треугольниками по 4 скруглённым углам (`WindowRect == ClientRect`);
  - `handle_hit_test_msg` передаёт в `on_hit_test_window_control` точные клиентские координаты из
    `lparam` сообщения `WM_NCHITTEST` (`WindowsWindowState::hit_test_mouse_position`), а не
    отстающий `GetCursorPos`.
  - `build.rs`: `generate_rust_binding` проверяет наличие баннера
    `Generated by Microsoft (R) HLSL Shader Compiler`, чтобы сборка под Wine не могла молча
    скомпилировать шейдеры встроенным `vkd3d-shader` (который ошибочно переводит `at - uint` в
    `ineg + utof` и превращает `color_fragment` в белый экран на профилях мониторов; под Wine
    обязателен `WINEDLLOVERRIDES="d3dcompiler_47=n;..."` с нативным `d3dcompiler_47.dll` рядом с
    `fxc.exe`).

## Такт кадров по монитору окна

GPUI будит окна из потока `VSyncProvider` по `DwmFlush`, а композиция DWM при мониторах разной
частоты идёт с частотой самого быстрого: окно на мониторе 120 Гц рядом с 280 Гц будилось 280 раз в
секунду, 2 или 3 будильника на кадр монитора — переходы шли ~245 к/с и неровно (4/4/8 мс). Chromium
0.4.9 рисует по vsync монитора окна (rAF).

- `src/platform.rs`, поток `VSyncProvider`: перед каждым ожиданием — монитор видимых окон
  (`windows_monitor`: `MonitorFromWindow(…, MONITOR_DEFAULTTONEAREST)` у видимых и не свёрнутых;
  окно на двух мониторах — тот, где его больше). Окна на разных мониторах или окон нет — `None`.
- `src/vsync.rs`, `wait_for_vsync(monitor)`: монитор есть — `IDXGIOutput::WaitForVBlank` его
  выхода. Выход ищется по всем видеокартам (`CreateDXGIFactory1` → `EnumAdapters1` → `EnumOutputs`,
  `DXGI_OUTPUT_DESC::Monitor`; монитор может висеть на встроенной, а рисовать дискретная) только
  при смене монитора, поэтому перенос окна на другой монитор меняет такт со следующего кадра.
  Монитора нет, выход не нашёлся или ожидание вернуло ошибку — как в GPUI, `DwmFlush` (поиск выхода
  повторяется не чаще раза в секунду, `OUTPUT_RETRY`). Ожидание короче 1 мс (монитор спит) —
  прежний откат на `sleep` интервала DWM.

Сетка кадров движения лаунчера (`crates/hlsr-gpui/src/motion/driver.rs`) остаётся: при окнах на
разных мониторах такт снова DWM, и она держит кадры окна на частоте его монитора.

**Шаг кадров** (`gpui::frame_divisor`, `vendor/gpui-pre/HLSR-PATCH.md`). `wait_for_vsync` ждёт
`gpui::frame_divisor(кадр)` vblank подряд — сейчас один: окна рисуют с частотой монитора (решение
владельца 22.11; прежний предел 60 к/с `w22-fps60` от 19.11 снят — лаунчер был заметно менее
плавным на мониторах 120+ Гц). Кадр монитора — `EnumDisplaySettingsW` его режима
(`WindowsDisplay::refresh_interval`), берётся вместе с выходом DXGI при смене монитора и
перечитывается раз в секунду. В ветке DWM (окна на разных мониторах) — тот же счёт по кадру
композиции, откат на `sleep` — тоже `interval × k`. Окна будит только этот поток, поэтому шаг
общий: переходы и бесконечное движение лаунчера, анимации сцены GPUI, окна установщика и апдейтера
и кадр в ответ на ввод. Вернуть предел — только в `frame_divisor`, поток и сетка движения берут
его оттуда.

## Кернинг

`src/direct_write.rs`, `apply_font_features`: к `liga`, `clig`, `calt` по умолчанию добавлен `kern`
(выключается явным `kern 0`). С типографикой, которую GPUI ставит каждому куску (`SetTypography`),
DirectWrite кернинг сам не включал: «AV» 18,49 px вместо 17,81, «ко» 15,47 вместо 15,14 (Rubik 14 px),
а Chromium 0.4.9 (`font-kerning: auto`) кернит всегда. Строки были шире, чем в 0.4.9, и переносы
другие: первая строка описания «Спонсорства» с разрядкой — 620,03 px вместо 619,69 при `max-width:
620px`, «или» уходило на вторую строку. С кернингом ширины строк совпадают с Chromium до 0,01 px.
Проверка — `crates/hlsr-gpui/tests/text_kerning.rs` (настоящий DirectWrite, без окон).

## Цветные эмодзи (COLR v1)

Растеризатор DirectWrite GPUI (`color_layers`, `rasterize_color`) знал только COLR v0: слои глифа одним
цветом каждый. Segoe UI Emoji Windows 11 (1.70) — COLR v1, дерево заливок с линейными и радиальными
градиентами (объёмные Fluent-эмодзи); Chromium 0.4.9 рисует его через Skia. У GPUI реакции новостей
(👍 ❤️ 🔥 😮 🎉) выходили плоскими.

- `src/direct_write.rs`, `paint_color_glyph` (для `is_emoji`, из `raster_bounds` и `rasterize_glyph`):
  `IDWriteFactory8::TranslateColorGlyphRun` с `DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE` и уровнем
  `ID2D1DeviceContext7::GetPaintFeatureLevel` (COLR v0 DirectWrite отдаёт тем же деревом), каждый
  прогон — `ID2D1DeviceContext7::DrawPaintGlyphRun` (не цветные глифы прогона — `DrawGlyphRun`
  чёрным). Цель — `ID2D1DCRenderTarget` (`D2D1_RENDER_TARGET_TYPE_SOFTWARE`, BGRA с умноженной
  альфой, 96 dpi: DIP = пиксель устройства) на DIB сверху вниз (`Dib`, своё GDI, без COM и видеокарты).
  Фабрика, цель и кисть (`ColorPainter`) заводятся при первом эмодзи и живут в `DirectWriteState`
  (`OnceLock` + `Mutex`: фабрика однопоточная, а `raster_bounds`/`rasterize_glyph` идут под чтением
  `RwLock`); на глиф — только DIB и `BindDC`. Холст — с запасом em вокруг начала глифа (`ColorCanvas`);
  нарисованное дошло до края — запас вдвое, до 4 em, дальше предупреждение в журнал. `raster_bounds` —
  наименьший прямоугольник с ненулевой альфой, `rasterize_glyph` вырезает его, альфа снимается
  (`straight_bgra`, как у `into_straight_bgra`: смешивание спрайтов — `SRC_ALPHA`). GPUI просит границы и
  сразу пиксели того же глифа: последний холст хранится (`color_glyph`), отрисовка одна на глиф и размер.
- Запасной путь: нет `ID2D1DeviceContext7` или `IDWriteFactory8` (Windows 10 до 11), глиф не
  цветной (`DWRITE_E_NOCOLOR`) или Direct2D ничего не нарисовал — `None`, дальше прежние слои COLR v0;
  ошибка Direct2D — в журнал и туда же. На Windows 10 Segoe UI Emoji и так только COLR v0.
- Пользовательский Segoe UI Emoji. На машине владельца в `%LOCALAPPDATA%\Microsoft\Windows\Fonts`
  лежит Segoe UI Emoji 1.29 (Windows 10: только COLR v0, с чёрной обводкой). DirectWrite ставит его
  выше системного 1.70 — и в наборе шрифтов, и в системной подстановке, поэтому эмодзи шли из него
  при любом растеризаторе. Chromium на той же машине рисует системный (снимок Edge headless: объёмные
  эмодзи без обводки); видимо, его прокси шрифтов (`DWriteFontProxyImpl`) отдаёт рендереру файлы папки
  `Windows\Fonts` раньше пользовательских.
  `shadowed_emoji_fallback` (в `DirectWriteTextSystem::new`): если первый Segoe UI Emoji набора
  пользовательский, а дальше есть системный (`IDWriteFontSet3::GetFontSourceType`), то
  `IDWriteFontFallback::MapCharacters` проходит по всем символам пользовательского шрифта (`ProbeText`
  — источник текста для анализа) и всё, что системная подстановка отдаёт ему и что есть в системном
  шрифте (`HasCharacter`), в своей подстановке (`IDWriteFontFallbackBuilder`) берётся из коллекции с
  одним системным файлом; дальше — `AddMappings` системной подстановки, остальное как было. Символы
  только пользовательского шрифта уходят туда же и получают его глиф, а не пустой квадрат. Проход —
  только символы пользовательского шрифта, одним вызовом на отрезок одного шрифта: на машине владельца
  1,6 мс (debug), время — в строке журнала. Подстановка ставится текстовому формату
  строки, если у шрифта нет своих `FontFallbacks` (в лаунчере их нет; иначе она не ставится —
  `shortcut` в коде). Без такого пользовательского шрифта ничего не меняется. Подделать его в тесте
  нельзя (тип источника `DWRITE_FONT_SOURCE_TYPE_PER_USER` ставит система):
  `shadowed_emoji_font_is_replaced` проверяет ветку там, где он стоит, иначе — что подстановки нет.
- `DrawGlyphRun` текстового рендерера: грань из подстановки GPUI находил по имени семейства
  (`font_face_to_font` → `select_and_cache_font`) и получал пользовательский файл, а номера глифов —
  от системного. Если найденная по имени грань не та же (`IDWriteFontFace5::Equals`), заводится
  `FontInfo` с самой гранью прогона (семейство, типографика, подстановка, коллекция — от найденной).
- `Cargo.toml`: возможности `windows` `Win32_Graphics_Direct2D`, `Win32_Graphics_Direct2D_Common`.

Чего нет: SVG- и растровых цветных глифов (как и раньше — одноцветно); явное имя семейства
«Segoe UI Emoji» в `Font` по-прежнему находит пользовательский файл (лаунчер эмодзи так не задаёт).

## Цвета по профилю монитора

Chromium 0.4.9 переводит кадр из sRGB в ICC-профиль монитора окна (`ColorProfileReader`:
`GetICMProfileW` по DC устройства монитора; `gfx::ICCProfile`, skcms), GPUI отдавал sRGB как есть.
На мониторе с охватом шире sRGB (DISPLAY1 владельца, Dell AW2723DF, `AW2723DF.icm`) цвета 0.5 были
насыщеннее, чем у 0.4.9: (219,97,162) вместо (206,105,160).

- `src/color_profile.rs` (новый): `profile_path(HMONITOR)` — путь профиля (`GetICMProfileW`, своя
  привязка через `windows_core::link!`), `ColorTransform::load(путь)` — чтение и разбор матричного RGB-профиля ICC
  v2/v4 (`rXYZ`/`gXYZ`/`bXYZ`, `rTRC`/`gTRC`/`bTRC`: `curv` — степень или таблица, `para` — пять типов
  ICC). Профили с белой точкой не D50 отбрасываются, как в Chromium (crbug.com/847024); не RGB и не
  матричные (только таблицы A2B) — без перевода. Перевод: матрица «линейный sRGB → линейный RGB
  монитора» (sRGB → XYZ D50 skcms, затем обратная матрица монитора) и обратные кривые каналов
  таблицей в 4096 точек (деление пополам по кривой профиля). `apply` — тот же расчёт на ЦП.
  Перевод, который в 8 битах ни у одного цвета сетки через 15 не меняет больше чем на 1
  (`changes_nothing`: профиль sRGB Windows, монитор без своего профиля), не включается.
- `src/shaders.hlsl`, `color_vertex`/`color_fragment` (модуль `color` в `build.rs` и
  `ShaderModule::Color`): треугольник на всю цель; пиксель кадра — без умножения на альфу, точный
  sRGB → линейный, матрица, обратная кривая из `Texture1D` (две точки и линейно), снова умножение на
  альфу и своё округление до 8 бит (у преобразования видеокарты в UNORM допуск 0,6 ULP: значения
  с дробью около 0,5 уходили вниз, и проход расходился с ЦП на 1 у 3 % каналов).
- `src/directx_renderer.rs`:
  - `ColorPass` — шейдеры, матрица (`ColorParams`, `b2`), кривые (`t1`), проход `draw(кадр → цель)`;
  - `update_color_profile()` (из `draw_window` в `events.rs`, каждый кадр монитора) — монитор окна
    (`MonitorFromWindow`, ближайший: где окна больше, как `ScreenWin` Chromium). Путь профиля
    проверяется при смене монитора и на сообщениях, где его перечитывает Chromium
    (`ScreenWin::OnWndProc`: `WM_DISPLAYCHANGE`, `WM_ACTIVATEAPP` с активацией, `WM_SETTINGCHANGE` с
    `SPI_SETWORKAREA` → `color_profile::displays_changed`); новый путь — файл читается и кривые
    считаются в своём потоке, как у `ColorProfileReader`, кадр их не ждёт. Готовый перевод, если он
    другой, ставится, и кадр рисуется заново целиком (`force_render`). Поэтому смена профиля монитора
    в «Управлении цветом» берётся, когда лаунчер снова активен; первые кадры после запуска и переноса
    окна — в прежнем переводе, пока профиль читается (у Chromium так же);
  - `draw`: после `render` — проход перевода из промежуточной текстуры в буфер цепочки, затем
    `present`;
  - `DirectXResources::route_color`: с переводом `render_target` — промежуточная текстура кадра
    того же формата (её видят снимки подложки стекла и `render_to_image`, то есть в них sRGB, как
    прежде), `frame_view` — она же на входе прохода, `output_view` — буфер цепочки; без перевода всё
    как было, промежуточной текстуры нет. `resize` отпускает и `output_view` (буфер цепочки) и
    создаёт промежуточную текстуру нового размера; потеря устройства пересоздаёт проход
    (`rebuild_color`); не вышло — ошибка в журнал, кадр без перевода, путь забыт: следующее событие
    дисплея или смена монитора читают профиль и пробуют снова.
- `src/display.rs`: `get_monitor_info` и `available_monitors` — `pub(crate)`.

Отличие от Chromium: обратная кривая — по таблице профиля каждого канала; skcms заменяет таблицы
одной параметрической кривой (`skcms_MakeUsableAsDestinationWithSingleCurve`). На `AW2723DF.icm`
(одна таблица на три канала) числа совпадают с Chromium (тест ниже). Смешение полупрозрачного у
Chromium идёт в цветах монитора, здесь — в sRGB до перевода; у непрозрачного разницы нет.

Цена: проход на видеокарте — 0,007 мс на кадр 1600 × 900 и 0,021 мс на 2560 × 1440 (метки времени
D3D11, отладочная сборка, шейдер без оптимизации; кадр монитора 280 Гц — 3,57 мс), память —
промежуточная текстура размера окна (1600 × 900 — 5,5 МБ). Чтение профиля (файл и таблица кривых) — ~11 мс в
отладочной сборке, в своём потоке; в кадре остаются `GetICMProfileW` на событиях дисплея и
`MonitorFromWindow` каждый кадр монитора. На мониторе без своего профиля
перевода, текстуры и прохода нет.

Остальные файлы — как в пакете crates.io (`Cargo.toml` нормализован пакетом, `Cargo.toml.orig`,
`Cargo.lock`, `LICENSE-APACHE`).

## Откаты инициализации DirectWrite

На части систем Windows (повреждённый `FontCache`, битая запись реестра `Fonts`, хуки `dwrite.dll`)
`DirectWriteTextSystem::new` падал с `0x800700EA` (`ERROR_MORE_DATA`) — GPUI вызывал
`IDWriteFactory3::GetSystemFontCollection(..., checkForUpdates = true)` на `SHARED`-фабрике без
откатов и без контекста COM-вызовов, хотя Chromium 0.4.9 на тех же машинах запускался.

- `src/direct_write.rs`:
  - `init_factory_and_system_collection` / `query_system_font_collection` /
    `fallback_system_font_collection`:
    1. `DWRITE_FACTORY_TYPE_SHARED` → `IDWriteFactory3::GetSystemFontCollection(false, …, false)`
       (`checkForUpdates = false`), при ошибке — базовый `IDWriteFactory::GetSystemFontCollection(…, false)`
       (как в Chromium);
    2. при ошибке `SHARED` — новая фабрика `DWRITE_FACTORY_TYPE_ISOLATED` (в обход `FontCache`) с
       теми же двумя попытками v3 → v0;
    3. при отказе обеих — сборка `IDWriteFontCollection1` напрямую из базовых файлов
       `%SystemRoot%\Fonts` (`Segoe UI`, `SegUIVar`, `Segoe UI Emoji/Symbol`, `Consolas`, `Arial`,
       `Tahoma`) через `CreateFontFileReference` + `IDWriteFontSetBuilder1`, в обход `FontCache` и
       реестра `Fonts`.
  - Каждый COM-шаг в `DirectWriteTextSystem::new` обёрнут в `.context(...)`, а промежуточные отказы
    пишутся через `log::warn!` (попадают в `main.log`).
  - `DirectWriteState::can_refresh_system_fonts`: если коллекция собрана откатом из `Windows\Fonts`
    или повторный `GetSystemFontCollection(..., true)` при поиске шрифта отказал, дальнейшие
    переопросы пропускаются без спама в журнал.
  - `shadowed_emoji_fallback` запускается только когда системная коллекция получена от DirectWrite.
- `src/directx_renderer.rs`, `get_font_info`: `DWriteCreateFactory(SHARED)` → откат на `ISOLATED`,
  при ошибке `CreateRenderingParams` — стандартные параметры DirectWrite (`gamma = 1.8`,
  `grayscale_enhanced_contrast = 1.0`, `subpixel_enhanced_contrast = 0.5`, `is_bgr = false`) вместо
  `.unwrap()`.

## Почему снимок перед меткой — ровно подложка

GPUI рисует примитивы по `DrawOrder`, который даёт `BoundsTree`: примитив получает порядок
наибольшего ключа (порядок, вид) среди уже вставленных, что легли на его коробку, или на 1 больше,
если вид того ключа выше `max_shared_kind` нового. У тени `max_shared_kind` — тень. Отсюда:

- всё, что нарисовано раньше метки и легло на коробку блока, идёт раньше неё: меньший порядок или
  тот же порядок и вид «тень», вставленная раньше (у одинаковых ключей сортировка сохраняет порядок
  вставки);
- всё, что нарисовано позже и легло на коробку (свои тени блока, заливка, дети, стекло, соседи
  сверху), идёт позже: тот же порядок только у теней (они встают после метки по вставке) и у видов
  выше тени;
- примитивы, которые на коробку не легли, на снимок не влияют.

Непрозрачные прямоугольники GPUI рисует до всех пачек (с глубиной), поэтому без деления в снимок
попадали бы непрозрачные дети блока и соседи сверху; с делением результат кадра тот же: прозрачное
до метки проверяется по глубине прямоугольников до метки, а более поздние непрозрачные ложатся
поверх него без смешивания.

Слои (`Scene::push_layer`) GPUI ставит только у строк текста; метка в слой не попадает.

## Цена

На кадр с метками — деление непрозрачного прохода (лишние вызовы отрисовки по числу меток) и проход
по пачкам для `cuts`. Не чаще раза в 50 мс — копия места блока на видеокарте и чтение на следующих
кадрах без ожидания: на поток окна ложатся `Map`, копия строк и сравнение с прошлым снимком. Замеры —
`docs/gpui/reports/polish-backdrop.md`.

## Перенос на новую версию GPUI

Копировать пакет новой версии и перенести места `HLSR:`. Проверить, что не изменились:
`BoundsTree::insert` и `PrimitiveKind::max_shared_kind` (тень делит порядок только с тенями), вставка
слоёв (`Scene::insert_layer`), порядок пачек (`BatchIterator`), непрозрачный проход и его глубина
(`quad_depth`, `opaque_quad_vertex`), `paint_drop_shadows` (тень без размытия — коробка
`cover_bounds`), вызов `request_frame` в `draw_window`. Такт: цикл потока `VSyncProvider` в
`begin_vsync_thread` и `wait_for_vsync` (если GPUI перейдёт на `DCompositionWaitForCompositorClock`,
он тоже идёт с частотой композиции, а не монитора окна — правка нужна та же). Кернинг: если
`apply_font_features` в новой версии сама включает `kern`, правка не нужна — проверяет
`text_kerning.rs`. Эмодзи: если GPUI сам научится COLR v1 (`color_layers` с `COLR_PAINT_TREE`), правка
`paint_color_glyph` не нужна; подстановка и грань прогона в `DrawGlyphRun` — пока GPUI находит грани
подстановки по имени семейства. Цвет: `draw` (проход после `render`), `resize` (отпустить виды
буфера цепочки до `ResizeBuffers`), `handle_device_lost_impl`, свободные слоты `t1`/`b2` у пиксельного шейдера
и то, что пачки по-прежнему сами ставят свои шейдеры, состояния и `t1` на каждый вызов.

## Проверки

- `cargo test -p gpui-pre-windows --lib backdrop` — 3 теста `backdrop.rs`: место среза между тем,
  что под блоком и над ним (фон, тень соседа | своя тень, заливка, кнопка), пропуск пустых мест,
  повтор байтов неизменившегося снимка. Тест `keyboard::tests::test_keyboard_mapper` пакета
  зависит от раскладки системы и падает и без патча.
- `cargo test -p gpui-pre-windows --lib vsync` — 4 теста `vsync.rs`: без монитора — прежние ветки
  DWM; одно ожидание — `frame_divisor` кадров, неудачное обрывает счёт; выход основного монитора
  находится и ожидание идёт по его vblank (промежутки — его кадр × `frame_divisor`, а не кадр самого
  быстрого монитора).
- `cargo test -p gpui-pre-windows --lib reaction_emoji` — реакции, подставленные к Segoe UI (настоящий
  DirectWrite, без окон): 5 цветных глифов, у каждого сплошных цветов больше 100 и в 4 раза больше,
  чем у слоёв COLR v0 того же глифа (у 👍 396 против 15). `HLSR_EMOJI_PNG=<папка>` — глифы в PNG.
  Там же `color_canvas_bounds_and_clipping` (пустой холст, край) и `shadowed_emoji_font_is_replaced`
  (пользовательский Segoe UI Emoji: 👍 у системной подстановки — его, у своей — системного).
- `crates/hlsr-gpui/tests/emoji_capture.rs` — окно с реакциями на Rubik 12/24/48 px на невидимом
  столе: `python scripts/slint/headless-win.py cargo test -p hlsr-gpui --features dev-hooks --test
  emoji_capture -- --ignored`; снимок в `target/snap/emoji/`. Доля плавных шагов цвета в строке 48 px
  — не меньше 90 % от той же меры по снимку Chromium (`emoji.html`, Edge headless): x1 — 25,22 %,
  x1,25 — 28,16 %; GPUI x1 — 24,66 %.
- `crates/hlsr-gpui/tests/backdrop_capture.rs` — настоящее окно на невидимом столе:
  `python scripts/slint/headless-win.py cargo test -p hlsr-gpui --features dev-hooks --test
  backdrop_capture -- --ignored`. В снимке — фон и полупрозрачное поверх фона, без своей тени,
  заливки, непрозрачного ребёнка блока и соседа сверху; кадр с меткой и без неё совпадает байт в
  байт. Тест ловит деление без непрозрачного прохода (в снимок попадает ребёнок) и пропущенный
  проход после метки (кадр расходится).
- `cargo test -p gpui-pre-windows --lib color_profile -- --nocapture` — 5 тестов `color_profile.rs`:
  на `AW2723DF.icm` (есть только на машине владельца, без него пропуск) — числа Chromium 0.4.9
  ((219,97,162) → (206,105,160), (17,39,75) → (24,38,73) и ещё четыре); профиль sRGB Windows ничего
  не меняет, Adobe RGB меняет, CMYK не берётся; формулы `para`; проход на настоящей видеокарте даёт
  ровно `apply` у 4096 цветов сетки, 256 серых и чисел Chromium, прозрачное не трогает, и его цена
  по меткам времени; профили мониторов этой машины через `GetICMProfileW`.
- `cargo test -p gpui-pre-windows --lib fallback_font_collection` — сборка откатной системной
  коллекции напрямую из `%SystemRoot%\Fonts` (находит `Segoe UI` в обход `GetSystemFontCollection`).
