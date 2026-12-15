# Integration test

Request thật tới các server, gửi bằng Postman hoặc bằng `postman/run-collection.mjs` (in raw request/response, không so sánh kết quả). Xem [postman/README.md](postman/README.md).

- **remote-server** (`crates/remote`, cổng 3100): `postman/remote-server.postman_collection.json`.
- **session-store test** (cổng 8091, chạy bằng các file ở thư mục này): `postman/session-store.postman_collection.json`.

## Store test cho session-store

Cần Docker.

```bash
./up.sh      # build session-store từ code hiện tại, chạy ở 127.0.0.1:8091
./down.sh    # tắt và xoá hết dữ liệu test
```

```bash
postman/run-session-store.sh
```

Store này có project Docker, cổng và Postgres riêng, không đụng tới stack ở `crates/remote`. Postgres nằm trong RAM: tắt là mất dữ liệu. Đổi cổng bằng `IT_PORT`. Sửa code server xong thì chạy lại `./up.sh`; việc đó giữ dữ liệu đang có, trừ khi container Postgres bị tạo lại.

Store này không có Qdrant, nên chỉ tìm theo từ khoá và kết quả luôn cố định. Phần tìm theo nghĩa được test ở `crates/session-store/tests/semantic_search`.

`config.toml` khai báo hai org và bốn token test công khai (chỉ dùng cho store test này):

| Org | Token ghi | Token đọc | Dùng cho |
| --- | --- | --- | --- |
| `…00f1` Fixture | `sst_it_write_fixture` | `sst_it_read_fixture` | Bộ Postman session-store; folder `00-data` xoá rồi gửi lại dữ liệu mẫu |
| `…00e1` Real data | `sst_it_write_real` | `sst_it_read_real` | Session thật do local server gửi vào |

Cho local server gửi session thật vào org Real data, ví dụ từ thư mục gốc:

```bash
SESSION_STORE_URL=http://127.0.0.1:8091 SESSION_STORE_API_TOKEN=sst_it_write_real SESSION_STORE_ORG_ID=00000000-0000-4000-8000-0000000000e1 pnpm run dev
```
