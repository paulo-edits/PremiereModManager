# Handoff — PremiereModManager (PMM)

**Última atualização:** 2026-12-28  
**Branch ativa & vencedora:** `main` (promovida de `exp/drawbot-display-list` em `268bfaf` + Hub & SDK v1 + fix `0x88990015`)  
**Status do build:** `target\release\pmm.exe` (**469 KB**, Hub + Auto-Attach + CLI) + `target\release\pmm_runtime.dll` (**628 KB**) + `mods/timeline_tweaks/mod.json` + `sdk/` compilados limpos (`3/3` testes unitários passando, 0 warnings).

---

## 1. Visão, Setup do Usuário & Regras Inegociáveis
- **Objetivo:** Deixar a timeline do **Adobe Premiere Pro 2027** (Windows x64) genuinamente fluida (**60–144 FPS** reais no zoom, scroll, pan e uso diário) mantendo **100% do visual nativo do Premiere** (waveforms reais, nomes de clipes, badges `fx`, transições, régua, scrollbars e o tema escuro customizado do usuário).
- **Stack:** Rust puro **zero dependências externas**, compila offline com `rustc` + MSVC 2022 BuildTools via `.\build.ps1`.
- **Ambiente real do usuário:**
  - `Adobe Premiere Pro 2027` (`798 MB`, `.text` = `647 MB`, 1.023.018 funções em `.pdata`).
  - Mod do **Windhawk** forçando o Premiere a rodar em **100% de escala** enquanto o Windows está em **150%**.
  - Tema customizado carregado: `premiere-pro-theme_1.2.0_812087.dll` (cor de fundo da timeline `THEME_BG = [0.059, 0.067, 0.094, 1.0]`).
  - Timeline de teste pesada: ~28 tracks (`V1..V14`, `A1..A11`, `Music`, `SFX-M`, `Mix`) e centenas de clipes/ajustes.
- **Princípios inegociáveis:**
  1. **100% não-destrutivo:** nunca modificar arquivos em `C:\Program Files\Adobe\`. Tudo roda em memória via injeção e some ao fechar o Premiere.
  2. **AOB signatures only:** zero RVAs hardcoded no código Rust (todos os hooks usam `scan_region` em `.text`).
  3. **Disciplina de engenharia (CRÍTICO!):**
     - **UMA mudança pequena e verificada por vez** — nunca empilhar 3 features arriscadas no mesmo build.
     - **Sempre validar offsets de structs do Premiere em runtime (logando valores reais)** antes de desenhar UI ou escrever neles.
     - **Sempre rodar `cargo check --release`** antes de pedir pro usuário fechar o Premiere.
     - **Nunca copiar instruções RIP-relative** (`call rel32`, `lea reg, [rip+...]`) para trampolins inline.
     - **Nunca chamar COM `Release()` dentro de TLS `Drop`** (causa crash no `ExitProcess`).
     - **Idioma & postura:** Português direto, conciso e brutalmente honesto com números reais — nunca exagerar nem assumir que algo funcionou sem medir/ver.

---

## 2. Mapa das 4 Branches no Git

1. **`exp/drawbot-display-list` *(ATIVA — VENCEDORA ESCOLHIDA PELO USUÁRIO, commit estável `e41a20f` + WIP local)***
   - **Conquistas validadas em 27–28/12/2026:**
     - `4ca55ec`: **Crash Reporter ao fechar 100% ELIMINADO!** Causa raiz diagnosticada via VEH + PDB/disassembly: `hook_MeasureString` dereferenciava `*(font + 0x58) == 0x7` (`READ @ 0x7`) no shutdown; `WM_DESTROY`/`WM_QUIT` nunca chegavam a `DispatchMessageW`. Corrigido com hooks IAT em `DestroyWindow` + `PostQuitMessage` + guard `SHUTTING_DOWN` (`PostQuitMessage(0) — full synchronous teardown on UI thread`, zero crash!).
     - `79cf406`: **Hand Tool (`H`) a 144 FPS (`0,22–0,35 ms/frame`, 3.720+ frames sem erro)** + easing zero-salto (`idle_timeout` `145 ms → 450 ms`, commit em `cur`) + `H`/`V`/`Z` preservando a pirâmide + throttle `6 ms` (~165 Hz).
     - `7b1b1e8`: `MeasureString` cache restaurado via validação da vtable dentro de `[DWrite.dll base .. base + SizeOfImage)` (bloqueia `0x7`, restaura hits sem voltar o crash).
     - `e41a20f`: **Otimizações do motor nativo (`WM_PAINT`):**
       - `OSSolidBrush` color-keyed cache (`+0x1945DC00`, AOB única no body `+0x1945DC40`, `rgba` em `os_brush+0x08`, `ID2D1RenderTarget::CreateSolidColorBrush` vtable `[8]` direto pulando mutex/map global do Premiere): **`BrushCache` saltou de `50% → 99,9%` (`100.000 / 100.073`)!**
       - User-mode `GDI32!RectInRegion` cache (via `GetRegionData` em stack + invalidação em `CombineRgn`/`OffsetRgn`/`DeleteObject`/`EndPaint`): **`99,0%` hits (`200.000 / 201.970` syscalls `NtGdiRectInRegion` evitados!)**.
       - `d2d_bitmap_pool`: **`99,3–99,5%`** allocs GPU evitadas (`20.500 / 20.650`); `WM_PAINT`: `avg=4,01 ms`, `p50=0,80 ms`, `p95=27,05 ms` (caiu de `46 ms`).
     - `1211468`: **Hand Tool (`H`) com inércia suave (`flick & glide`) + Zoom pelo Teclado (`3`/`4`/`=`/`-`/`\`) a 144 FPS** com `focus_tick` + `center_px` auto-calibrado, zero saltos em reversões (`current_visual_pose()`), clamping de limites e proteção de régua/auto-scroll.
     - **Playhead ao vivo a 144 FPS + Scrollbar Horizontal / Bolinhas `O` a 144 FPS + Correções Visuais D2D (validado pelo usuário):**
       - Hooks AOB em `TimelineView::OnCurrentTimeChanged (+0x21F79E40)`, `EditLineTimeIndicator::Draw (+0x220C8610)` e `TimeBarControlAppearance::DrawPlayheadThumb (+0x2364EFF0)` + guarda em `ID2D1RenderTarget::FillRectangle`/`DrawLine` durante `is_capturing_tile()` bloqueando o 2º `FillRect` azul `1×911 px` (`rgb(97,146,239)`) para tiles 100% livres de Playhead, preservando 100% dos números e tracinhos da régua.
       - Corrigido bug de `DUMMY_RECT_GEOM` em render targets offscreen (restaurou 100% dos tracinhos `| ' ' ' ' |` da régua), `hook_RtDrawBitmap` usando tamanho lógico `(logical_w, logical_h)` em até 8 vtables de `ID2D1RenderTarget` (sem bucketing de ícones `≤ 64×32`), e removido override `ALIASED` no `PushAxisAlignedClip`.
       - **Barra de scroll/zoom horizontal (`O━━━━━━━O`) a 144 FPS (`0,37–0,74 ms/frame`)**: captura exata do retângulo nativo (`track=254..3201`, `thumb=1273..1572`, `y=971..984`) direto do D2D, arrasto de barra + bolinhas `O` simétricas sem tremor nem pulos, restauração silenciosa após pré-captura e soltura 1:1.
     - **Scroll Vertical Smooth a 144 FPS (`Ctrl + Wheel` em Vídeo e Áudio — funcionou de primeira!):**
       - Hook AOB em `TrackSectionScrollModel::VerticalScroll (+0x2209A990)` + resolução exata da banda vertical via `UI_Node::GetParentRect` (`vtbl[7]`) em `TrackViewArea` (`TimelineView+0x170`) e `section` (validado em runtime: `tv_rc=[0, 60, 3222, 911]`, `sec_rc=[0, 543, 3222, 368]`, `vp_h=368` → `band=(603.0..971.0)` exato no pixel).
       - Compositor GPU dedicado `VTile` (`MAX_VTILES=6`, máx 2 blits por frame) deslizando juntos Track Headers (`0..hw`) + clips (`hw..track_r`) dentro da banda da seção, mantendo travados régua, divisória Vídeo/Áudio, outra seção e barra inferior, com Playhead 144 FPS ao vivo por cima e pré-captura silenciosa + clamping dinâmico nos limites.
       - Telemetria real medida na sessão: `Pyramid GPU replay: 0,30–0,73 ms`, `d2d_bitmap_pool: 99,5%` (`11.500/11.561`), `BrushCache: 99,2%`, `RectInRegion: 97,9%`, `OnCurrentTimeChanged: 58,9–59,0 Hz` (`17,0 ms`).
   - **Módulos ativos em `pmm_config.ini`:** `redraw_coalescer`, `display_cache`, `text_layout_cache`, `d2d_bitmap_pool`, `drawbot_accel`, `drawbot_display_list`, `smooth_timeline` (`gpu_timeline = false`, `stack_profiler = false`).

2. **`main`** (`214816b`)
   - Baseline PMM v0.1 + `gpu_timeline.rs` (janela filha D3D11 Always-On renderizando 868 clipes em `0,07 ms/frame`, zero clipes sumindo). Super fluida, mas UI reconstruída do zero com cara de protótipo (sem waveforms reais nem todos os detalhes nativos).

3. **`exp/drawbot-d3d11`** (`f46eb33`)
   - Fase 1 do `drawbot_accel.rs` (Brush/Geom LRU + HW RectGeom). `WM_PAINT p95: 46 ms → 40,25 ms`. Usuário testou lado a lado com a branch 2 e preferiu claramente a branch 2.

4. **`exp/cole-native-fastpaint`** (`3fb01b6`, WIP arquivada para referência)
   - Experimentos nativos inspirados no vídeo do `@cole_editing` (vídeo salvo em `C:\Users\Paulo\.gemini\antigravity\brain\22d415a2-37be-428e-baf2-2ad488b8c2c1\.user_uploaded\media_1798405375327_aff1b634.mp4`).
   - Provou o pool bucketed `64×16` (zerou `NtGdiDdDDICreateAllocation` de `47,3% → 0,0%`), `PushAxisAlignedClip` com `D2D1_ANTIALIAS_MODE_ALIASED`, singleton dummy geometry para retângulos/linhas e cache de largura ASCII/`U+2026`. **Todas essas partes 100% seguras já foram portadas para `exp/drawbot-display-list` (`afceb3d`).**
   - Os hooks agressivos em `ClipDraw::Draw` + `UpdateWaveform` + `ClipDrawUpdater` derrubaram `SLOW WM_PAINT` `5,4×`, mas quebraram waveforms/`fx` e `WM_WHEEL` continuou em `~21–25 ms` — por isso a branch 2 venceu.

---

## 3. O Que Está Funcionando na `exp/drawbot-display-list` (`afceb3d`)

- `crates/pmm_core`: `pe.rs` (IAT main & all modules), `aob.rs` (scanner AOB com wildcards), `detour.rs` (trampolins x64), `win32.rs`, `lib.rs` (Config/Logger/Mod trait).
- `crates/pmm_runtime/src/lib.rs`:
  - `hook_BeginPaint`: consulta `GetUpdateRgn(hwnd, rgn, 0) == SIMPLEREGION (2)` **antes** de `BeginPaint` limpar a região. Garante que `COMPLEXREGION` (Alt+Tab, hover, repaints parciais) **nunca** sejam tratados como full-tile capture.
  - `hook_DispatchMessageW`: ignora auto-repeat de teclas modificadoras (`Shift`/`Ctrl`/`Alt`) no `WM_KEYDOWN`; libera todos os COMs de forma síncrona na thread de UI no `WM_DESTROY` da `TIMELINE_HWND` e no `WM_QUIT`; para a thread do `redraw_coalescer` no `WM_QUIT` e `DLL_PROCESS_DETACH`.
- `crates/pmm_runtime/src/mods/drawbot_display_list.rs`:
  - Hook em `OSSurfaceInterface::FillPath` (`+0x1945FC30`) + vtable `ID2D1RenderTarget` slots **`[48, 49]`** (`BeginDraw` / `EndDraw`).
  - Lê `start_tick`, `zoom_scale` e `header_w` **ao vivo** da `TimelineView` no `BeginDraw` (zero dessincronia em pré-capturas).
  - Só captura tile quando `is_simple_rgn && r.left <= 2 && r.top <= 2 && r.right >= cw - 2 && r.bottom >= ch - 2` e `draw_calls >= 4`.
  - Margens seguras verificadas nos prints do usuário: `TOP_BAR_H = 28.0`, `RIGHT_SB_W = 30.0`, `BOT_SB_H = 26.0`.
  - Pré-captura antecipada *look-ahead*: `+55%` / `-55%` no scroll horizontal, `1,60×` no zoom-out, refresh nítido em `1,28×` no zoom-in, cooldown `45 ms`, filtro `ANISOTROPIC (4)` ao reduzir e `LINEAR (1)` ao ampliar.
- `crates/pmm_runtime/src/mods/drawbot_accel.rs` *(versão limpa & 100% fiel visualmente)*:
  - Hooks em `Brush_GetOrCreate` (`+0x19460390`), `BuildPathGeometry` (`+0x194612A0`, com singleton `ID2D1RectangleGeometry` zero-alloc para Rect/Line), `DrawImage` (`+0x1945F700`).
  - Vtable `ID2D1RenderTarget` slots **`[22, 23, 26, 45]`** (disjuntos de `[48, 49]`): HW `FillRectangle`/`DrawRectangle`/`DrawLine`, `src_rect` para bitmaps bucketed, `PushAxisAlignedClip` `ALIASED (1)`.
- `crates/pmm_runtime/src/mods/d2d_bitmap_pool.rs`: 512 slots / 256 MB, buckets `64×16` via `CreateBitmap` + `CopyFromMemory` sub-rect (**99,2%** avoided GPU allocs).
- `crates/pmm_runtime/src/mods/text_layout_cache.rs`: cache de `Create[Monitor]RenderingParams`, `MeasureString` (16K LRU + fast-path exato para timecodes tabulares `0-9:;. -`), `CreateTextLayout` (4K LRU, ignora `max_width` quando `NO_WRAP`).
- `crates/pmm_runtime/src/mods/redraw_coalescer.rs`: coalescing de retângulos disjuntos + `clear_burst()` + `stop_flusher()`.
- `crates/pmm_runtime/src/mods/display_cache.rs`: inline detour process-wide em `USER32!EnumDisplayDevicesW`.
- `crates/pmm_runtime/src/mods/smooth_timeline.rs`: hooks AOB em `SetZoomAroundPoint` (`+0x21F6F570`) e `SetViewRange` (`+0x21F81100`), timer `7 ms` (~144 Hz).

---

## 4. Internals Verificados do Adobe Premiere Pro 2027 (Referência Rápida)

### Structs & Offsets Verificados
- **`TimelineView` (`this` em `SetZoomAroundPoint` / `SetViewRange`):**
  - `+0x108`: ponteiro para o objeto da scrollbar horizontal (`0x220D3A40`)
  - `+0x1A8`: `i32` `header_w` (no setup do usuário = `252 px`)
  - `+0x1C8`: `i64` `start_tick` (`TICKS_PER_SEC = 254_016_000_000.0`)
  - `+0x1D0`: `f64` `zoom_scale` (segundos por pixel)
- **`dvaui::drawbot::d2d::OSSurfaceInterface` (vtable `+0x26FF9560`):**
  - `+0x60`: `*mut c_void` (`ID2D1HwndRenderTarget` que implementa `ID2D1DeviceContext`)
  - `+0x88`: `u8` `begin_called`
  - Métodos: `DrawImage (+0x1945F700, 20B)`, `DrawString (+0x1945FA50)`, `FillPath (+0x1945FC30, 15B)`, `Brush_GetOrCreate (+0x19460390, 15B)`, `BuildPathGeometry (+0x194612A0, 15B)`, `StrokePath (+0x19466910, 16B)`, `PaintRect (+0x194667D0, 15B)`.
- **Vtable `ID2D1RenderTarget` / `ID2D1DeviceContext` (verificada contra `d2d1.h`/`d2d1_1.h` + disassembly):**
  - `[4] CreateBitmap`, `[8] CreateSolidColorBrush`, `[15] DrawLine`, `[16] DrawRectangle`, `[17] FillRectangle`, `[19] FillRoundedRectangle`, `[20] DrawEllipse`, `[21] FillEllipse`, `[22] DrawGeometry`, `[23] FillGeometry`, `[26] DrawBitmap`, `[28] DrawTextLayout (+0xE0, origin packed u64)`, `[30] SetTransform`, `[45] PushAxisAlignedClip`, `[46] PopAxisAlignedClip`, `[47] Clear`, `[48] BeginDraw`, `[49] EndDraw`, `[52] GetDpi`, `[57] CreateBitmap1`, `[67] CreateCommandList`, `[74] SetTarget`, `[75] GetTarget`, `[83] DrawImage`.
- **Handlers & Structs Adicionais Verificados (27–28/12):**
  - `OSSolidBrush::CreateD2DBrush`: `+0x1945DC00` (body AOB única de 33B em `+0x1945DC40` = `fn_start + 0x40`, 0% RIP-relative). Cor RGBA `D2D1_COLOR_F` fica em `os_brush + 0x08..+0x18`.
  - `TrackSectionScrollModel::VerticalScroll` (`+0x2209A990`, prólogo 14B RIP-free, retorna `u8` bool se moveu!):
    - Usuário rola tracks verticalmente com **`Ctrl + Wheel`**, passando `delta = ±17` px por notch!
    - Offsets verificados no disassembly de `+0x2209A990`:
      - `this + 0xF0` (`i32`): `viewport_height` (altura visível da seção Vídeo ou Áudio)
      - `this + 0x104` (`i32`): `cur_scroll_pos` (posição atual em pixels)
      - `this + 0x108` (`i32`): `content_height` (altura total das tracks; `max_scroll = (content_height - viewport_height).max(0)`)
      - `this + 0x70..+0x78`: GUID de tipo (Vídeo rola bottom-up, Áudio rola top-down).
  - `TimelineView::SetZoomAroundPoint` (`+0x21F6F570`): `r8` aponta para `{ x: i32 }`; internamente chama `SetViewRange (+0x21F81100)`.
  - `OSSurfaceInterface::IsRectVisible` (`+0x19462D20`): chama `GDI32!RectInRegion` (agora cacheado 99,0% em user-mode).

---

## 5. Lições Duras — O Que NÃO Repetir
1. **NUNCA escreva diretamente em `*(TimelineView + 0x1C8)` ou `*(TimelineView + 0x1D0)` fora do `SetViewRange`:** isso dessincroniza `TimelineView` de `TrackContentView`, `Ruler` e `ScrollBar` e quebra zoom + scroll + drag.
2. **NUNCA desenhe UI (como scrollbar falsa) lendo offsets não validados em runtime:** `sb_model+0x18/+0x20` ainda não foram logados/confirmados em runtime — sempre logar antes de confiar.
3. **NUNCA empilhe Hand Tool + Scrollbar falsa + mudança de `WM_LBUTTONDOWN` juntos:** uma única melhoria isolada por build, testada pelo usuário antes da próxima!
4. **NUNCA baixe `RIGHT_SB_W` abaixo de `30.0`:** a barra vertical da direita tem ~28 px com borda e entra dentro dos tiles escalados.
5. **NUNCA relaxe o check `SIMPLEREGION` + `(0,0)→(W,H)` no `on_begin_paint`:** Alt+Tab manda `COMPLEXREGION` com bounding box de tela cheia e apaga toda a timeline se for capturado.
6. **NUNCA pule `Update.AudioClip.Waveform` (`+0x221FC950`):** o caller (`+0x221FD3A0`) já apagou os ponteiros da waveform antes de chamá-la.

---

## 6. Próximos Passos Recomendados (UM passo pequeno e validado por vez!)

**Objetivo claro do usuário:** levar **aquela mesma sensação de animação smooth elegante a 144 FPS** (igual ao `Alt+Scroll` e `Shift+Scroll`) para **todas as interações da timeline** — sem regredir a estabilidade do `e41a20f`!

1. ~~**Passo 1 — Finalizar centralização exata do Zoom pelo Teclado + Playhead 144 FPS**~~ ✅ **CONCLUÍDO & VALIDADO!**
2. ~~**Passo 2 — Scrollbar Horizontal & Bolinhas `O` de Zoom a 144 FPS**~~ ✅ **CONCLUÍDO & VALIDADO!**
3. ~~**Passo 3 — Scroll Vertical Smooth a 144 FPS (`Ctrl + Wheel` nas tracks `V1..V14` e `A1..A11`)**~~ ✅ **CONCLUÍDO & VALIDADO!**
4. ~~**Passo Final — Promoção, PremiereMods Hub, Auto-Attach & SDK v1**~~ ✅ **CONCLUÍDO & VALIDADO!**
   - `exp/drawbot-display-list` promovida para `main` (`268bfaf`).
   - **PremiereMods Hub** (`pmm.exe --hub` / `--watch`) com UI limpa aprovada, tela separada por mod, `Atividade` resumida + log técnico, auto-attach automático (proteção contra dupla injeção), e opção *Iniciar com o Windows* (`HKCU\...\Run`).
   - **`TimelineTweaks` v1.0.0** (`mods/timeline_tweaks/mod.json`) expondo apenas a opção limpa **`Timeline Suave`** (que controla os 7 módulos internos de performance juntos).
   - **SDK v1 para Mods Externos** (`sdk/pmm_mod_sdk.h`, `sdk/README.md`, `external_loader.rs`) via C ABI `PmmHostApi` + `pmm_mod_init`.
   - **Corrigido `D2DERR_WRONG_RESOURCE_DOMAIN` (`0x88990015` / `-2003238891`)** no auto-attach (`38e2a8d`, `5547f3f`): atraso de `5s` pós-splash, auto-cura no `hook_DcEndDraw`, e escopo de cache de brushes/bitmaps restrito ao `TIMELINE_DC` persistente. Validado com **0 erros**, **`0,35 ms/frame` GPU replay**, **`97,4%` bitmap pool** e **`PostQuitMessage(0)`** limpo.
