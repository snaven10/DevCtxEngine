# Evaluación pública

> 🇬🇧 [Read in English](../14-public-evaluation.md)

Una suite reproducible que mide dos cosas que publican los competidores: la
**calidad de recuperación** sobre un conjunto público de búsqueda de código, y
el **payload de sesión** (llamadas a herramientas, tokens devueltos al agente,
costo estimado) sobre un checkout fijado de este repositorio.

La suite **no** forma parte de `cargo test`. Necesita el modelo de embeddings,
un índice y — para el split completo de CoSQA — una descarga. Los tests por
defecto, clippy y fmt no dependen de ella.

---

## Qué mide

### Calidad de recuperación

Consultas de [CoSQA](https://github.com/Jun-jie-Huang/CoCLR) (ACL 2021):
preguntas reales de la web, cada una con una función Python gold. El corpus se
materializa como un repositorio git de archivos `snippets/{id}.py`, se indexa
con DevCtxEngine y se busca en tres modos: `keyword`, `vector` e `hybrid`.
El reranking está apagado. Las métricas son a nivel de **documento**.

| Métrica | Significado |
|---|---|
| Recall@k | Fracción de consultas cuyo snippet gold está entre los *k* primeros |
| MRR | Media de `1/rank` (0 si el gold no aparece) |
| nDCG@10 | Relevancia binaria, un documento gold |

El conjunto por defecto es una **muestra comprometida**: las 80 primeras
consultas del test publicado, sus golds y 240 distractores. `--dataset
cosqa-test --fetch` baja el split completo (500 consultas, 6 267 funciones).

### Payload de sesión

Doce preguntas sobre este repositorio. Tres políticas con script, no un LLM
en vivo: `grep-read`, `devctx-json` y `devctx-compact`. El informe suma
llamadas a herramientas, tokens (caracteres / 4) y costo estimado (por
defecto **3,00 USD por millón de tokens de entrada**).

---

## Cómo ejecutarla

```bash
cargo build --release -p devctx-cli -p devctx-eval
./target/release/eval --devctx ./target/release/devctx
```

O `./scripts/eval.sh`. Los informes quedan en `eval-out/report.md` y
`eval-out/report.json`.

La primera corrida descarga `minilm-l6` (~90 MB). Las siguientes lo reutilizan.

---

## Primeros resultados

Medido el 2026-12-30, Linux x86_64, CPU, `minilm-l6`, muestra CoSQA
comprometida (80 consultas, 318 snippets) y las tareas de sesión sobre este
repositorio (`devctx 0.11.0`). Se reproduce con `./scripts/eval.sh`.

### Recuperación (muestra CoSQA)

| Modo | Recall@1 | Recall@5 | Recall@10 | MRR | nDCG@10 |
|---|---:|---:|---:|---:|---:|
| keyword | 0.625 | 0.838 | 0.900 | 0.725 | 0.768 |
| vector | 0.875 | 0.975 | 0.975 | 0.923 | 0.936 |
| hybrid | 0.738 | 0.950 | 0.988 | 0.830 | 0.868 |

En esta muestra, la búsqueda vectorial lidera MRR y Recall@1; la híbrida
lidera Recall@10 (79/80). Keyword es la más débil, como cabe esperar en
consultas web que a menudo no comparten identificadores con la función gold.

### Payload de sesión (12 tareas, este repositorio)

| Política | Éxito | Llamadas | Tokens de búsqueda | Tokens totales | Media tokens/tarea | Costo est. (USD) |
|---|---:|---:|---:|---:|---:|---:|
| grep-read | 12/12 | 67 | 298741 | 727145 | 60595 | 2.1814 |
| devctx-json | 10/12 | 24 | 18580 | 367606 | 30634 | 1.1028 |
| devctx-compact | 10/12 | 24 | 5070 | 354097 | 29508 | 1.0623 |

Los tokens de búsqueda son solo el payload de `search` (o `rg`). Compact es
unas 3,7× más chico que JSON en estas tareas (5 070 frente a 18 580). El
total incluye leer el primer hit, que domina ambas columnas de DevCtxEngine.
Grep-read encuentra los 12 gold porque las palabras clave se eligieron de
esos archivos; lo paga con más llamadas y un payload mayor.

Los dos fallos de DevCtxEngine (`rrf-fusion`, `index-pipeline`) son consultas
cuyo archivo gold no estaba entre los 5 primeros hits híbridos. Los gold se
escribieron antes de medir y no se editaron después.
