# Handoff — PremiereModManager (PMM)

## 1. Visão & Regras do Projeto
- **Objetivo:** Framework modular de mods e otimização **real** de performance para **Adobe Premiere Pro** (Windows x64), escrito em **Rust puro** (zero dependências externas, compila offline com `rustc` + MSVC 2022 BuildTools via `.\build.ps1`).
- **Princípios inegociáveis:**
  - **100% não-destrutivo:** nunca modificar arquivos em `C:\Program Files\Adobe\`. Tudo roda em memória via injeção e some ao fechar o Premiere.
  - **Otimização real (sem truques baratos):** não esconder waveforms/thumbnails, não usar overlay de screenshot, não duplicar `WM_MOUSEWHEEL`, não colocar HUD poluindo a tela, nem toggles desnecessários pro usuário final.
  - **Sobreviver a updates:** localizar funções internas por **AOB signature scanning**, não por RVAs fixos.

## 2. Estado Atual do Repositório (v0.1 — 0 warnings, 0 erros, 2/2 testes passando)
- `crates/pmm_core` — motor compartilhado:
  - `pe.rs`: parser PE x64 + IAT hooking (`hook_iat_main` e `hook_iat_all_modules` process-wide)
  - `aob.rs`: scanner AOB com wildcards `??` (unit-testado)
  - `detour.rs`: trampolins inline x64 com `FlushInstructionCache` (unit-testado)
  - `lib.rs`: trait `Mod`, `ModContext`, `Config` (`pmm_config.ini`), logger (`pmm.log`)
- `crates/pmm_runtime` (`pmm_runtime.dll`) — host + 4 mods embutidos:
  1. `redraw_coalescer`: agrupa tempestades de `InvalidateRect` em RAM (−99,7%, de até 48.000/s pra ~20/s) + defer de `UpdateWindow` / `RedrawWindow(RDW_UPDATENOW)` durante bursts.
  2. `display_cache`: cache process-wide de `EnumDisplayDevicesW/A` em todas as DLLs carregadas, invalidado em `WM_DISPLAYCHANGE` / `WM_DPICHANGED` (zero perda visual).
  3. `smooth_timeline`: animação contínua nativa (`dt`-independente, `timeBeginPeriod(1)`, timer 8 ms na UI thread) interceptando `SetZoomAroundPoint` e `SetViewRange` via AOB.
  4. `stack_profiler` *(opt-in via `pmm.exe --profile`)*: amostra `WM_PAINT` em `pmm_profile.txt`.
- `crates/pmm_cli` (`pmm.exe`) — CLI (`--list`, `--status`, `--profile`, `--target`).
- `tools/` — scripts Python read-only de engenharia reversa (`analyze_timeline.py`, `find_scroll_zoom.py`, `find_wheel_handler.py`, `inspect_prologues.py`, `check_callers.py`, `verify_sigs.py`).

## 3. Descobertas Verificadas no Adobe Premiere Pro 2027 (798 MB `Adobe Premiere Pro.exe`)
- Quase todo o stack `dvaui`/`drawbot`/`HandlerTimeline` é linkado estaticamente dentro de `Adobe Premiere Pro.exe` (`.text` = 647 MB, 1.023.018 funções em `.pdata`).
- Janela principal da timeline: `class='DroverLord - Window Class'` (no setup atual: `3233x995`).
- **Perfil real de CPU (3.165 amostras durante `WM_PAINT` / `WM_MOUSEWHEEL`):**
  - `ntdll.dll` + `ucrtbase.dll` (heap alloc/free + locks): **~25%** do `WM_PAINT` / **~21%** do `WM_MOUSEWHEEL`
  - `Adobe Premiere Pro.exe`: **18,4%** (`WM_PAINT`) / **31,1%** (`WM_MOUSEWHEEL`)
  - `d2d1.dll`: **16,0%** (`WM_PAINT`) / **8,8%** (`WM_MOUSEWHEEL`) — *nota: `ID2D1DeviceContext` / `DCRenderTarget` / `HwndRenderTarget` padrão deram 0 hits; investigar qual caminho interno de `d2d1.dll` o Premiere usa.*
  - `DWrite.dll` + `TextShaping.dll`: **10,0%** (`WM_PAINT`) / **11,3%** (`WM_MOUSEWHEEL`)
  - `nvwgf2umx.dll` + `d3d11.dll`: **10,7%** (`WM_PAINT`)
  - `win32u.dll`:
    - `NtDxgkSubmitPresentToHwQueue` (`+0x4044`): caiu de **14,8% → 1,2%** com `redraw_coalescer`
    - `NtUserInvalidateRect` (`+0x1344`): **9,6%** no `WM_MOUSEWHEEL` → **−99,7%** com `redraw_coalescer`
    - `NtUserEnumDisplayDevices` (`+0x2F44`): **5,8%** (`WM_PAINT`) / **2,1%** (`WM_MOUSEWHEEL`) → alvo do `display_cache`
- **Assinaturas AOB únicas de 32 bytes (1 único hit em 647 MB de `.text`):**
  - `TimelineView::SetZoomAroundPoint` (`+0x21F6F570`, prólogo 20B):
    `48 89 5C 24 10 56 57 41 56 48 83 EC 40 48 8B 81 B8 00 00 00 48 8B F1 48 81 C1 B8 00 00 00 49 8B`
    - Assinatura: `(this: *mut c_void, new_scale: *const f64, anchor_tick: *const i64)`
    - `[this + 0x1D0]` = `f64` escala atual de zoom.
  - `TimelineView::SetViewRange` (`+0x21F81100`, prólogo 14B):
    `48 89 5C 24 10 C5 FB 11 54 24 18 55 56 57 48 83 EC 50 41 0F B6 E9 48 8B DA 48 8B F9 80 B9 E8 01`
    - Assinatura: `(this: *mut c_void, start_tick: i64, zoom_scale: f64, notify: u8, redraw: u8)`
    - `[this + 0x1C8]` = `i64` `TickTime` inicial atual.
- **Outros endereços já mapeados para as próximas fases:**
  - `HandlerTimeline` MouseWheel handler: `0x21F72EF0..0x21F734FB` (zoom step = `0.1`, scroll horizontal = `r12d * -30`).
  - `dvaui::UI_ScrollView::SmoothScrollScale`: `0x1947FB10..0x194800AF` (chama `UI_ScrollView::SetScrollPosition` em `0x194821A0` com `(f32, f32)` empacotado em `rdx`).
  - **Lição aprendida:** não pular `Update.AudioClip.Waveform` (`+0x221FC950`) porque desencaixa as waveforms do clipe.

## 4. Próximos Passos Imediatos
1. Rodar `.\build.ps1`, executar `pmm.exe` no Premiere Pro 2027 e verificar `pmm.exe --status` (confirmar matches AOB + hits do `display_cache` process-wide).
2. Estender `smooth_timeline` para **scroll vertical contínuo** (`UI_ScrollView::SetScrollPosition` via AOB).
3. Implementar otimizações reais sem perda visual:
   - **Cache LRU em `IDWriteFactory::CreateTextLayout`** (atacar os 10–12% de `DWrite` + `TextShaping`).
   - **Call-stack profiler real** (unwinding de stack em `WM_PAINT`) para descobrir quem está causando os **25% de `ntdll/ucrtbase`** (heap/locks) e **16% de `d2d1.dll`** (investigar `TimelineCache` / `D2DCacheInterface`).
4. Estruturar o ecossistema de mods futuros do `PremiereModManager` (outros mods além da timeline).