# Handoff — PremiereModManager (PMM)

**Última atualização:** 2026-12-27  
**Branch ativa & vencedora:** `exp/drawbot-display-list` (commit limpo `afceb3d`)  
**Status do build:** `target\release\pmm.exe` + `target\release\pmm_runtime.dll` + `target\release\pmm_config.ini` recompilados limpos direto de `afceb3d`.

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

1. **`exp/drawbot-display-list` *(ATIVA — VENCEDORA ESCOLHIDA PELO USUÁRIO, commit `afceb3d`)***
   - **Arquitetura:** Pirâmide de até 16 tiles GPU `ID2D1Bitmap1` (`D2D1_BITMAP_OPTIONS_TARGET`) capturados diretamente do `ID2D1HwndRenderTarget` do Premiere + pré-captura silenciosa *look-ahead* sem flash (`SILENT_REPLAY_POSE`) + compositor não-sobreposto de no máximo 3 blits (`0,38–0,55 ms/frame`!) + aceleração segura de Drawbot (`drawbot_accel.rs`) + pool de VRAM bucketed `64×16` (`98,9–99,2%` de alocações evitadas).
   - **Resultado medido (PID `41588`, commit `afceb3d`):**
     - **840+ frames de replay GPU** a **`0,38–0,55 ms/frame`** (`hr = 0x00000000`, zero erros).
     - `d2d_bitmap_pool`: **`98,9–99,2%`** GPU allocs evitadas (`13.500 / 13.606`).
     - `GeomCache`: **`78,0%`** hits; `BrushCache`: **`55%`** hits.
     - **Veredito do usuário em `afceb3d`:** *"não tô vendo quase glitch nenhum, no máximo alguns poucos saltos e talz, mas no geral, isso tá BOM???"* — foi a **única** branch que realmente entregou fluidez de 120–144 FPS preservando o visual nativo completo.
   - **Módulos ativos em `pmm_config.ini`:** `redraw_coalescer`, `display_cache`, `text_layout_cache`, `d2d_bitmap_pool`, `drawbot_accel` *(versão 100% segura sem tocar em `ClipDraw`/`UpdateWaveform`)*, `drawbot_display_list`, `smooth_timeline` (`gpu_timeline = false`, `stack_profiler = false`).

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
- **Handlers da Timeline:**
  - `TimelineView::OnMouseWheel`: `+0x21F72EF0` (1547B) — chama `SetZoomAroundPoint (+0x21F6F570)`, `VerticalScroll (+0x2209A990, prólogo 14B RIP-free, AOB única de 32B: 40 57 41 57 48 83 EC 38 48 8B F9 44 8B FA 48 8B 89 80 00 00 00 48 85 C9 0F 84 CC 00 00 00 E8 ED)` e `SetViewRange (+0x21F81100)`.
  - `ClipDraw::Draw`: `+0x2203B940` (`+0x08..+0x14` `xywh: f32`, `+0x31` `selected: u8`, `+0x29C..+0x2A8` `rgba: f32`).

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

O usuário deixou claro que **quer acelerar a timeline inteira (não só a área do wheel)** — mas **sem regredir a estabilidade do `afceb3d`**. Ordem segura:

1. **Passo 1 — Confirmar baseline `afceb3d` + checar Crash Reporter no exit:**
   - A build limpa de `afceb3d` já está compilada em `target\release\`. Confirmar se o aviso de crash ao fechar o Premiere finalmente sumiu com o `release_all_now()` síncrono em `WM_DESTROY`/`WM_QUIT`.
2. **Passo 2 — Zerar os "poucos saltos" no final do easing (mudança minúscula e 100% segura em `smooth_timeline.rs`):**
   - Hoje `idle_timeout` em `afceb3d` está em `145 ms` e, quando dispara antes de convergir, pula direto pra `st.zoom_target_log` / `st.scroll_target_tick`.
   - Subir `idle_timeout` para `450 ms` e, caso dispare, dar commit em `st.zoom_cur_log` / `st.scroll_cur_tick` (onde a tela já está — **zero teleporte**). Testar isoladamente!
3. **Passo 3 — Acelerar Hand Tool (`H`) e Pan com botão do meio (isolado, SEM tocar em `view+0x1C8` e SEM scrollbar falsa):**
   - Primeiro adicionar 5 linhas de log temporário para confirmar os valores reais de `SetViewRange` durante drag com botão do meio / Hand Tool (absoluto vs. incremental) e depois ligar no `drive_display_list_frame` com commit limpo no `WM_MBUTTONUP`/`WM_LBUTTONUP`.
4. **Passo 4 — Scrollbar horizontal viva a 144 FPS (isolado):**
   - Primeiro logar `sb_model+0x18/+0x20` em runtime para validar se realmente batem com `[0, total_ticks]` da sequência; só depois renderizar a scrollbar viva (ou chamar o repaint só da faixa da scrollbar).
5. **Passo 5 — Scroll vertical contínuo (`0x2209A990`):**
   - Lembrar que tracks de vídeo (`V1..V14`) e áudio (`A1..A11`) rolam de forma **independente** acima/abaixo da linha divisória V/A.
6. **Passo 6 — Finalização pro dia a dia:**
   - Promover `exp/drawbot-display-list` para `main`.
   - Adicionar modo `--watch` / auto-attach no `pmm.exe` (para anexar automaticamente sempre que o Premiere abrir).
