# Embedding model chạy trực tiếp trên Mac

Chạy model embedding bằng `llama-server` (llama.cpp) trên GPU của chip M2 qua Metal, không dùng Docker.

## Cài một lần

```bash
brew install llama.cpp
./download.sh
```

`download.sh` hỏi trước khi tải và kiểm tra SHA-256. Thêm tên model để tải model khác, ví dụ `./download.sh bge-m3`.

## Dùng hằng ngày

| Lệnh | Việc |
| --- | --- |
| `./embed.sh on [model]` | Bật |
| `./embed.sh off` | Tắt |
| `./embed.sh restart [model]` | Bật lại hoặc đổi model |
| `./status.sh` | Xem model đã tải, RAM, GPU và tạo thử một vector |
| `./test.sh` | Hỏi text cần nhập, in nguyên văn JSON server trả về |
| `./test.sh --mau` | Thử 3 câu hỏi mẫu, báo ĐẠT hoặc SAI |
| `./test.sh "câu hỏi" "đoạn 1" "đoạn 2"` | Chấm điểm từng đoạn theo độ gần nghĩa |

`status.sh` trả mã thoát 0 khi chạy tốt, 1 khi có lỗi hoặc đang nạp, 3 khi đang tắt.

Địa chỉ mặc định là `http://127.0.0.1:8088/v1/embeddings`, chỉ máy này gọi được. Container trong Docker Desktop gọi qua `http://host.docker.internal:8088/v1`. Server không tự bật khi khởi động máy.

## Model

Máy này là Apple M2, GPU 10 nhân, RAM 24 GB. Các model dưới đây có file GGUF để chạy bằng llama.cpp.

| Tên | File | Số chiều | Giấy phép | Khi nào dùng |
| --- | --- | --- | --- | --- |
| **`qwen3-0.6b`** (mặc định) | 639 MB | 1024 | Apache 2.0 | Model mà spec 05 của session-store dùng |
| `bge-m3` | 635 MB | 1024 | MIT | Để so sánh; không cần câu hướng dẫn cho câu hỏi |
| `qwen3-4b` | 2,5 GB | 2560 | Apache 2.0 | Cần chất lượng cao hơn, chấp nhận chậm hơn |
| `embeddinggemma-300m` | 334 MB | 768 | Gemma | Nhẹ nhất; mỗi đoạn tối đa 2048 token |

Không đưa vào: Qwen3 8B (bản Q8 là 8 GB, quá nặng để chạy nền cùng Docker) và EmbeddingGemma 2 (chưa thấy bản GGUF chính thức).

Điểm trong [SEA-BED](https://arxiv.org/html/2508.12243), benchmark cho ngôn ngữ Đông Nam Á. Qwen3 4B và EmbeddingGemma không có trong bài này.

| Model | Tiếng Việt, mọi loại bài | Tìm kiếm, mọi ngôn ngữ |
| --- | --- | --- |
| Qwen3 0.6B | 75,13 | 76,24 |
| bge-m3 | 75,91 | 73,56 |
| Qwen3 8B | 78,99 | 81,99 |

Điểm đo trên model gốc, còn file ở đây là bản nén Q8 hoặc Q4.

## Lưu ý

- Không trộn vector của hai model. Đổi model thì phải tạo lại toàn bộ vector.
- Với Qwen3, câu hỏi cần có câu hướng dẫn ở đầu, còn text lưu trữ thì không:
  `Instruct: <mô tả việc tìm>\nQuery: <câu hỏi>`
- Thêm model: thêm một dòng vào `models.conf`.
- Trang `http://127.0.0.1:8088` là trang chat có sẵn của llama-server. Model embedding không chat được, nên trang đó chỉ trả chữ vô nghĩa.
- `models/` và `run/` (log, pid) không được commit.
