# PremiereModManager — Mod SDK (v1)

Qualquer desenvolvedor (C, C++ ou Rust) pode criar um mod nativo para o **Adobe Premiere Pro** e carregá-lo pelo Hub do PremiereModManager sem modificar nenhum arquivo em `C:\Program Files\Adobe\`.

## Estrutura de um Mod Externo

Coloque uma pasta dentro de `mods/`:

```text
mods/
  meu_mod/
    mod.json
    meu_mod.dll
```

### Exemplo de `mod.json`

```json
{
  "id": "meu_mod",
  "name": "Meu Mod",
  "version": "0.1.0",
  "author": "Seu Nome",
  "category": "Workflow",
  "description": "Descricao curta do que o mod faz.",
  "type": "external",
  "entry": "meu_mod.dll",
  "enabled": true,
  "settings": {
    "minha_opcao": true
  }
}
```

## Entrypoint da DLL

Exporte `pmm_mod_init` (C ABI). O `pmm_runtime.dll` chama essa função automaticamente quando o Premiere Pro abre e o mod está ativado no Hub:

```c
#include "pmm_mod_sdk.h"

__declspec(dllexport) int32_t pmm_mod_init(const PmmHostApi* api) {
    if (!api || api->api_version < PMM_HOST_API_VERSION) return -1;
    api->log("meu_mod", 7, "Meu mod carregado!", 19);
    return 0;
}
```

## Boas Práticas
- **Use AOB signatures** (`api->scan_aob`) em vez de RVAs fixos para sobreviver a atualizações do Premiere.
- **Nunca copie instruções RIP-relative** em trampolins inline.
- **Nunca faça `COM Release()` dentro de TLS `Drop`**.
