# Kế hoạch chi tiết Sprint 01 VibeCode-Mux

**30/11–04/12/2026.** Cuối sprint, `main` có workspace build và test được trên Windows và Linux, kiểu dữ liệu điều khiển và codec VT100 cho daemon ở Sprint 02, bộ nạp cấu hình, và prototype Ticket Table chạy trong trình duyệt. Phase 1 Core MVP dự kiến nghiệm thu end-to-end vào cuối Sprint 06, ngày 08/01/2027. [Backlog](https://www.notion.so/42678aa53597812fb2f2d790645d78ad) · [Milestone Phase 1](https://www.notion.so/42678aa535978124a471f1c384030aa9)

## Trạng thái khi bàn giao kế hoạch

| Ticket | Ưu tiên | Điểm | Trạng thái |
| --- | --- | ---: | --- |
| [AFM-1 · Cargo workspace và CI](https://www.notion.so/42678aa5359781698ee5e990535408be) | P0 | 2 | Done · [PR #1](https://github.com/HendrixNguyen/vibe-codemux/pull/1) |
| [AFM-2 · Ticket domain types](https://www.notion.so/42678aa5359781e4adece1a4ac01334e) | P0 | 2 | Done · [PR #2](https://github.com/HendrixNguyen/vibe-codemux/pull/2) |
| [AFM-3 · JSON control RPC](https://www.notion.so/42678aa5359781e699eae12e06019fc8) | P0 | 2 | In Review · [PR #3](https://github.com/HendrixNguyen/vibe-codemux/pull/3) |
| [AFM-4 · Codec khung VT100](https://www.notion.so/42678aa535978148843af5d8226aa666) | P0 | 3 | To Do |
| [AFM-5 · Harness config](https://www.notion.so/42678aa5359781f3be54f09b62f3a996) | P0 | 3 | To Do |
| [AFM-6 · Project config](https://www.notion.so/42678aa53597818f8d8df4591addff6c) | P1 | 2 | To Do |
| [AFM-7 · Prototype HTML](https://www.notion.so/42678aa5359781149ca1c65b6aee0dfa) | P2 | 2 | To Do |

Tổng 16 điểm. Đã merge 4 điểm, có 2 điểm đang review và còn 10 điểm chưa bắt đầu.

## Lịch thực hiện

| Ngày | Công việc | Mốc trong ngày |
| --- | --- | --- |
| **T2 30/11** | Triển khai AFM-3 từ `main` sau khi AFM-2 merge. Đối chiếu wire format và chạy test trên Linux và Windows. | PR #3 sẵn sàng review, CI xanh và Notion ở `In Review`. |
| **T3 01/12** | Xử lý phản hồi AFM-3. Bắt đầu AFM-4 bằng fixture cho snapshot và các trường hợp chia nhỏ dữ liệu khi đọc. | Encode/decode round-trip và test đọc khung từng phần chạy qua. |
| **T4 02/12** | Hoàn thiện AFM-4 và mở PR. Bắt đầu AFM-5 bằng profile mặc định và fixture TOML toàn cục, theo project. | AFM-4 có test dữ liệu lỗi. AFM-5 có test cho một ID được override và một ID được giữ lại. |
| **T5 03/12** | Hoàn thiện AFM-5, làm AFM-6. Dựng phần HTML cơ bản của AFM-7 trong lúc chờ CI hoặc review. | Có PR AFM-5. AFM-6 có test config vắng mặt, config một phần và cấu hình hợp lệ. Prototype có bố cục bảng và drawer. |
| **T6 04/12** | Hoàn thiện AFM-6 và AFM-7. Dành cuối ngày cho sửa lỗi, review và demo. | Nghiệm thu bằng CI của `main` và mở prototype trên trình duyệt. |

Mỗi ticket dùng một PR riêng. Sau khi test theo tiêu chí ticket và CI Windows/Linux đều qua, đưa ticket sang `In Review`. Sau khi người dùng review và PR merge, chuyển sang `Done`. Nếu lịch trượt, ưu tiên AFM-3–5, sau đó AFM-6 rồi AFM-7.

## Chi tiết AFM-3 đang chờ review

### Phạm vi triển khai

1. Tái sử dụng `TaskTicket` từ AFM-2 cho `ServerEvent::TicketUpdated`. Giữ các trường `event` và `ticket` theo ví dụ §4.3.
2. Định nghĩa bốn `ClientRequest` theo §4.1. `CreateTicket` có `parent_id` tùy chọn, `PtyInputBytes` mang mảng byte, `PtyResize` mang số hàng và cột, và `TriageAction` hỗ trợ approve, reject, reply, merge và abort.
3. Bọc request/event trong `ControlMessage`. Message mới có `protocol_version: 1` ở cấp cao nhất. Dùng tag `request` cho lệnh và `event` cho thông báo. Khi giải mã payload có cấu trúc nhận diện được, giữ nguyên giá trị phiên bản để lớp nhận quyết định cách xử lý.

[Đặc tả kỹ thuật §4.1 và §4.3](https://docs.google.com/document/d/1LWTz4sx1mLJUjxRJxQOP1EzKBSD_u8XN/edit) · [Triển khai trong control.rs](../crates/core-protocol/src/control.rs)

### Kiểm thử và bàn giao

| Tiêu chí | Bằng chứng |
| --- | --- |
| Serialize và deserialize mọi request/event variant | Test kiểm tra JSON cho bốn request, đủ năm thao tác triage và event `ticket_updated` dùng payload AFM-2. |
| Có trường phiên bản để hỗ trợ thay đổi protocol | Test kiểm tra message mới mang phiên bản 1, message thiếu phiên bản báo lỗi và phiên bản khác được giữ lại khi payload vẫn đọc được. |
| Có bằng chứng TDD và CI | Commit `1208844` xác nhận test thất bại vì thiếu kiểu dữ liệu. Commit `e829542` qua 7 test AFM-3. Format, Clippy, build và workspace tests đều qua trên Windows và Linux. |

Chạy từ thư mục `vibe-codemux` trên nhánh `afm-3/control-rpc`.

```sh
cargo test -p core-protocol --test control_json --locked
```

[Mã test](../crates/core-protocol/tests/control_json.rs) · [Files changed của PR #3](https://github.com/HendrixNguyen/vibe-codemux/pull/3/files) · [CI AFM-3](https://github.com/HendrixNguyen/vibe-codemux/actions/runs/46427535230)

## Tiêu chí nghiệm thu các ticket còn lại

- **AFM-4.** Snapshot mang styled text runs, màu RGB 24 bit, thuộc tính và tọa độ con trỏ. Property tests xác nhận đọc từng phần và giữ đúng ranh giới giữa các khung. Decoder xử lý dữ liệu sai định dạng mà không panic. [AFM-4](https://www.notion.so/42678aa535978148843af5d8226aa666)
- **AFM-5.** Nạp năm profile mặc định `claude-code`, `codex`, `gemini-cli`, `kilo-code`, `opencode`. Cấu hình `<repo>/.fleet/harnesses.toml` ghi đè profile cùng ID từ `~/.agent-fleet/harnesses.toml`. TOML lỗi có chẩn đoán gồm đường dẫn và số dòng. [AFM-5](https://www.notion.so/42678aa5359781f3be54f09b62f3a996)
- **AFM-6.** Nạp base branch, lệnh verify, junction paths và giới hạn worker từ `.fleet/config.toml`. Khi thiếu trường, mặc định được kiểm tra cho `main`, `max_depth = 1` và `max_concurrent_workers = 5`. Test bao phủ cả file thiếu và file một phần. [AFM-6](https://www.notion.so/42678aa53597818f8d8df4591addff6c)
- **AFM-7.** Commit một prototype HTML/Tailwind trong `docs/ui-prototype/` của repo. Mở bằng trình duyệt, kiểm tra bốn lane ưu tiên, các trạng thái drawer, tỷ lệ chia 45/55 và màu Dark Carbon theo UI/UX Spec §6. [AFM-7](https://www.notion.so/42678aa5359781149ca1c65b6aee0dfa)

## Demo cuối sprint

1. Trên `main`, chạy `cargo test --workspace --locked` và đối chiếu kết quả với CI Windows/Linux.
2. Mở prototype HTML, kiểm tra bốn lane và thao tác mở, đóng drawer.
3. Chốt các PR đã merge và ghi rõ ticket còn `In Review` hoặc `To Do` trước khi bắt đầu Sprint 02.
