# Postman cho remote server và session-store

Hai bộ request:

- **remote-server** (`crates/remote`, cổng 3100): `remote-server.postman_collection.json`, phần lớn README này.
- **session-store test** (store riêng ở cổng 8091, bật bằng `../up.sh`): `session-store.postman_collection.json`, xem mục cuối.

- `remote-server.postman_collection.json`: 113 request, chia folder 00 → 99, có test script tự lưu id.
- `remote-server-local.postman_environment.json`: `base_url` = `http://localhost:3100` (cổng stack docker đang map), `access_token`.
- `get-token.py`: đăng nhập GitHub và lấy token cho Postman (xem bước 2).
- `session-store.postman_collection.json`, `session-store.postman_environment.json`, `run-session-store.sh`: bộ test session-store (xem mục cuối).
- `run-collection.mjs`: chạy collection không cần Postman, in và ghi log raw request/response (xem dưới).
- `generate.py`: sinh lại hai file trên. Sửa request ở đây rồi chạy `python3 generate.py`, đừng sửa tay file JSON.

## Dùng

1. Import cả hai file vào Postman, chọn environment *Remote server – local*.
2. Lấy token (đăng nhập GitHub). Postman không có nút đăng nhập GitHub cho server này: server dùng luồng *handoff* riêng (PKCE + `app_code`), không phải OAuth2 chuẩn nên tab Authorization của Postman không làm được. Có hai cách:
   - **Nhanh (khuyên dùng):** chạy script, đăng nhập GitHub trên trình duyệt nó mở ra:

     ```bash
     python3 get-token.py
     ```

     Script mở cổng `127.0.0.1:8765` để nhận `app_code`, tự đổi lấy token rồi ghi ra `remote-server-token.postman_environment.json` (đã gitignore, chứa token, đừng commit). Import file đó vào Postman và chọn environment *Remote server – local (đã đăng nhập)*. `access_token` cũng được chép vào clipboard. Đổi server bằng `--base-url`.
   - **Thủ công trong Postman:** chạy `00 Auth / 1. OAuth web init`, mở `authorize_url` (in ở Console) trên trình duyệt, đăng nhập GitHub. Trình duyệt chuyển về `return_to?handoff_id=...&app_code=...`: chép `app_code` trên thanh địa chỉ vào biến collection `app_code`, rồi chạy `2. OAuth web redeem`. Token được lưu vào environment đang chọn.

   Access token chỉ sống 120 giây. Collection tự làm mới token trước mỗi request khi token sắp hết hạn (pre-request của collection), và lưu `refresh_token` mới vào environment. Refresh token bị xoay vòng: dùng lại một refresh token cũ là server huỷ phiên, phải đăng nhập lại.
3. Chạy folder 01 → 05 theo thứ tự (Collection Runner hoặc newman). Mỗi request lưu id cho request sau. Đã có org sẵn thì chỉ cần chạy `01 / List organizations`: nó lấy org đầu tiên làm `org_id`.

   Request nào cần một biến còn trống (`{{org_id}}`, `{{project_id}}`...) sẽ không được gửi. Postman báo lỗi ở pre-request script, kèm tên request phải chạy trước để có biến đó.
4. Chạy `99 Cleanup` để xoá dữ liệu đã tạo.

Folder 06 (attachments) cần blob storage, 07 cần GitHub app / review worker / có notification sẵn; trên stack local chúng có thể trả lỗi. `Update member role` và `Remove member` cần biến `member_user_id` là một thành viên khác.

Chạy bằng newman (sau khi đã có `access_token`):

```bash
npx newman run remote-server.postman_collection.json -e remote-server-local.postman_environment.json --env-var access_token=$TOKEN --folder "01 Organizations & members" --folder "02 Projects, statuses, tags" --folder "03 Issues" --folder "04 Comments & reactions" --folder "05 Workspaces & pull requests" --folder "99 Cleanup"
```

## Chạy không cần Postman, xem raw request/response

`run-collection.mjs` đọc collection + environment, gửi request theo đúng thứ tự trong collection, và in **raw** từng request và response: dòng đầu, toàn bộ header, body. Tool không kiểm tra hay so sánh gì; `pm.test`/`pm.expect` bị bỏ qua. Script của collection vẫn được chạy, nhưng chỉ để lưu id cho request sau và tự làm mới token. Chỉ cần Node, không cài thêm gì.

```bash
node run-collection.mjs --list
```

Lệnh chạy hằng ngày đã lưu trong `run.sh` (folder 01 → 05 rồi dọn ở 99, bỏ `Logout`); tham số thêm được chuyển tiếp, ví dụ `./run.sh -q` hoặc `./run.sh --raw`:

```bash
./run.sh
```

Lệnh đầy đủ tương đương:

```bash
node run-collection.mjs -f "01 Organizations & members" -f "02 Projects, statuses, tags" -f "03 Issues" -f "04 Comments & reactions" -f "05 Workspaces & pull requests" -f "99 Cleanup" -x "Logout" -x "Update member role" -x "Remove member"
```

- `-f/--folder`, `-r/--request`: chỉ chạy những folder/request này. `-x/--skip`: bỏ qua request (nên bỏ `Logout`, vì nó huỷ token).
- `--var key=value`: đặt biến, ví dụ `--var base_url=http://localhost:3000`.
- `-q`: không in ra màn hình, chỉ ghi file.
- Body JSON của request và response được định dạng lại (thụt lề 2 dấu cách) cho dễ đọc; body khác giữ nguyên. `--raw` để in đúng từng byte server gửi. Khi định dạng, `Content-Length` trong header vẫn là độ dài body gốc.
- Mặc định dùng `remote-server-token.postman_environment.json` (do `get-token.py` tạo), và ghi lại token mới vào file đó sau mỗi request. `--no-save-env` để tắt.

Log nằm ở `logs/<thời điểm>/` (đã gitignore vì có header `Authorization`):

- `NNN-<folder>-<request>.http`: raw request + response của từng request. Request phụ do script gửi (làm mới token) cũng được ghi, đánh dấu `request phụ`.
- `run.log`: tất cả nối liền, giống những gì in ra màn hình.
- `summary.json`: method, URL, status, thời gian từng request.
- `variables.json`: giá trị biến sau khi chạy (id đã tạo, token).

Dòng `# script ...: ...` cuối một request là lỗi trong script của collection (thường vì response không có id để lưu); request vẫn được gửi.

## Session-store test

`session-store.postman_collection.json` chứa toàn bộ 71 request của bộ test cũ (`requests/*.json` và `run.sh`, đã xoá; collection này thay thế chúng): mỗi file là một folder (`00-data` → `04-bad-requests`), mỗi bước là một request, bước có nhiều câu `queries` thành nhiều request. Phần `expect` cũ nằm trong mô tả từng request để tham khảo, không dùng để kiểm tra.

- Environment `session-store.postman_environment.json`: `base_url` = `http://127.0.0.1:8091`, `org_id` của org fixture, `write_token`/`read_token` là token test công khai trong `../config.toml` (chỉ dùng cho store test).
- Luôn chạy `00-data` trước: nó xoá dữ liệu cũ, gửi 11 session mẫu và lưu `project`, `other_project` cho các folder sau.

```bash
../up.sh
```

```bash
./run-session-store.sh
```

`./run-session-store.sh -f 00-data -f 02-search` chỉ chạy vài folder. Collection này là nguồn chính: sửa trực tiếp trong Postman rồi export đè file.
