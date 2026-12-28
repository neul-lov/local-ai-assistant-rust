# 사용한 모델 기록 (2026-12-28)

## 로컬 모델 (llama.cpp, GGUF)

삭제 직전 Mac의 `~/Library/Application Support/LocalAIAssistant/models`에 있던 파일입니다.

| 파일 | 용도 | 크기 (bytes) | SHA-256 |
|---|---|---|---|
| `Qwen3.5-9B-Q5_K_M.gguf` | 채팅 모델 | 6577841376 | `dc2a39aef291f91a9116ad214058da0d86eb648743a124bd8c333787c4b9c91c` |
| `Qwen3.5-0.8B-Q4_K_M.gguf` | 요청 분류용 소형 모델 | 532517120 | `bd258782e35f7f458f8aced1adc053e6e92e89bc735ba3be89d38a06121dc517` |
| `embeddings/Qwen3-Embedding-0.6B-Q8_0.gguf` | 임베딩 (`Qwen/Qwen3-Embedding-0.6B-GGUF`) | 639150592 | `06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439` |

## 코드·문서에 나오는 다른 모델 (실제 사용 여부는 확인하지 않음)

- 클라우드 라우팅: Groq `openai/gpt-oss-120b`, Google `gemini-3.8-flash`
- 로컬 카탈로그: `lmstudio-community/Qwen3.5-9B-MLX-4bit`, `unsloth/gemma-4-12b-it-GGUF` (`gemma-4-12b-it-Q5_K_M.gguf`)
