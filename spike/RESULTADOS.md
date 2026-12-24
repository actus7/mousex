# Etapa 0 — viabilidade de levar janelas entre computadores

## Windows (2026-12-23, i9-13900HX, Intel UHD + RTX 4060, Windows 10.0.26300): aprovado

Vídeo, na mesma máquina, sem rede (`mousex-window-spike video`), janela 1600×1000 coberta por outras:

| Codificador | Desenho → exibido, mediana / p95 | Codificar p95 |
|---|---|---|
| Intel Quick Sync com `MF_LOW_LATENCY` | 16–20 ms / 24–28 ms | 7–9 ms |
| Software da Microsoft | 24 ms / 40 ms | 20 ms |

- `MF_LOW_LATENCY` como atributo do codificador é obrigatório: sem ele o Quick Sync retém um quadro.
- Sem baixa latência no decodificador o laço trava perto do quadro 16. No produto, recusa desse ajuste é erro.
- O codificador precisa ser da mesma GPU do dispositivo D3D11 (o da NVIDIA recusa o da Intel): tentar um por um.
- Captura sem borda amarela e com a janela coberta: funciona.

Entrada (`mousex-window-spike entrada`), com hook engolindo o mouse físico simulado:

- O deslocamento físico não é cortado com o cursor na borda do monitor (4 bordas).
- Clique injetado com `INPUT_MARKER` ativa a janela, chega na coordenada certa, e a tecla seguinte chega a ela.
- Limite do teste: o "físico" foi simulado com `SendInput`, não com um mouse de verdade.

## Mac: pendente (`rodar-no-mac.sh`)
## Rede (cabo e Wi-Fi) e nitidez a olho: pendentes, na etapa 1
