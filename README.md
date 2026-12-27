# PremiereModManager (PMM)

Framework modular de mods e otimização real de performance para **Adobe Premiere Pro** (Windows x64), escrito em **Rust puro (zero dependências externas, 100% não-destrutivo)**.

> Nenhum arquivo da instalação do Adobe Premiere Pro é modificado em disco. Tudo roda em memória e some ao fechar o Premiere.

## Arquitetura

- **`crates/pmm_core`** — Motor compartilhado:
  - `pe`: parser PE x64 + IAT hooking por módulo ou **process-wide** (todas as DLLs carregadas)
  - `aob`: scanner de assinaturas AOB (Array of Bytes com wildcards `??`) para sobreviver updates do Premiere
  - `detour`: engine de trampolim inline x64 com verificação estrita de bytes + testes unitários
  - `config` / `logger`: parser de `pmm_config.ini` e log estruturado
- **`crates/pmm_runtime`** (`pmm_runtime.dll`) — Host de mods com trait `Mod` + mods embutidos:
  - `redraw_coalescer`: agrupa tempestades de `InvalidateRect` em RAM (−99,7%) + defer de `UpdateWindow`
  - `display_cache`: cache process-wide de `EnumDisplayDevicesW/A` em todas as DLLs gráficas (invalidado em `WM_DISPLAYCHANGE`, zero perda visual)
  - `smooth_timeline`: animação contínua nativa em `double`/`TickTime` direto no `TimelineView` (`SetZoomAroundPoint` + `SetViewRange`, localizado via AOB)
  - `stack_profiler` *(opt-in)*: profiler de call-stack real (`WM_PAINT` / `WM_MOUSEWHEEL`) para guiar otimizações reais de `ntdll` / `d2d1` / `DWrite`
- **`crates/pmm_cli`** (`pmm.exe`) — CLI gerenciador (`attach`, `--list`, `--profile`, `--status`).

## Como compilar e usar

```powershell
.\build.ps1
.\target\release\pmm.exe            # anexa os mods configurados em pmm_config.ini
.\target\release\pmm.exe --profile  # ativa o call-stack profiler para diagnóstico
.\target\release\pmm.exe --list     # lista processos do Premiere abertos
```
