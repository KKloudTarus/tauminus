# Luồng thao tác

[Chỉ mục](README.md) · [Inventory](inventory.md)

**Observed in runtime** là thao tác trên giao diện chạy với backend E2E. Mỗi dòng có số là một thao tác hoặc một cụm nhập và gửi liên tiếp. Click đếm lần bấm chuột, kể cả Ctrl+click. Điền bằng Playwright, phím, cuộn và khởi động tính 0 click. Không cộng chuẩn bị fixture hay thời gian chờ. Ảnh liên kết là trạng thái sau thao tác, dùng lại khi trạng thái trùng hoặc chỉ khác focus. Sơ đồ gom các bước theo giai đoạn. Không ngoại suy số click cho cách truy cập khác.

**Verified from source only** chỉ mô tả code. **Not reproduced** là chưa thấy được kết quả. **Not applicable on current main** chỉ dùng khi đường đi không áp dụng cho cấu hình được nói tới.

## 1. Hồ sơ mới → Local shell

**Observed in runtime** · 1 bước · 0 click

- Bắt đầu với storage trống, first-launch.
- Mục tiêu là đến dấu nhắc.
- Nhập lại, lựa chọn và xác nhận — không nhập, không có xác nhận.
- Kết quả — Home mở sẵn với dấu nhắc, có lối tắt kết nối và mở project. Đây là lần khởi tạo dữ liệu, chưa chạy installer.

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Mở ứng dụng với hồ sơ trống, chờ dấu nhắc | 0 | [workspace-default](screenshots/01-workspace/01-workspace-default-dark.png) |

## 2. Add host → SSH

**Observed in runtime** · 10 bước · 5 click

- Bắt đầu với Home chưa có host SSH.
- Mục tiêu là gửi lệnh qua tab SSH.
- Nhập lại, lựa chọn và xác nhận — dùng địa chỉ giả gồm user và port. Hai lần kiểm tra fingerprint và hai lần nhập mật khẩu trong fixture này. Giữ bash và tmux đã dò được.
- Kết quả — Ready hiển thị thông tin môi trường, sau xác thực lần hai tab nhận echo.

```mermaid
flowchart LR
  N0["Add host"] --> N1["Quick connect"] --> N2["Verify identity"] --> N3["Password"] --> N4["Choose environment"] --> N5["Ready"] --> N6["Verify identity"] --> N7["Password"] --> N8["Shell"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm Add host | 1 | [add-host](screenshots/02-hosts/01-add-host-dark.png) |
| 2 | Điền Quick connect bằng alice@prompt.test:22 | 0 | [quick-connect](screenshots/02-hosts/02-quick-connect-dark.png) |
| 3 | Enter | 0 | [verify-host](screenshots/02-hosts/03-verify-host-dark.png) |
| 4 | Bấm Trust and continue | 1 | [authentication](screenshots/02-hosts/04-authentication-dark.png) |
| 5 | Điền mật khẩu giả và nhấn Enter | 0 | [preflight](screenshots/02-hosts/05-preflight-dark.png) |
| 6 | Bấm Continue | 1 | [host-options](screenshots/02-hosts/06-host-options-dark.png) |
| 7 | Bấm Open prompt | 1 | [ssh-open](screenshots/02-hosts/07-ssh-open-dark.png) |
| 8 | Bấm Trust and remember | 1 | [ssh-password](screenshots/02-hosts/40-ssh-password-dark.png) |
| 9 | Nhập mật khẩu giả lần hai và Enter | 0 | [ssh-usable](screenshots/02-hosts/41-ssh-usable-dark.png) |
| 10 | Gõ echo over ssh và Enter | 0 | [ssh-echo](screenshots/02-hosts/42-ssh-echo-dark.png) |

## 3. Saved host → terminal

**Observed in runtime** · 2 bước · 2 click

- Bắt đầu với Build lab đã lưu [build-saved](screenshots/02-hosts/20-build-saved-dark.png).
- Mục tiêu là mở shell.
- Nhập lại, lựa chọn và xác nhận — chọn host và Connect, không cần nhập lại ở fixture này.
- Kết quả — tab hiện Welcome to reconnect.test.

```mermaid
flowchart LR
  N0["Build lab"] --> N1["More actions"] --> N2["Connect"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm More actions for Build lab | 1 | [saved-menu](screenshots/02-hosts/21-saved-menu-dark.png) |
| 2 | Bấm Connect | 1 | [build-shell](screenshots/02-hosts/22-build-shell-dark.png) |

## 4. Project hiện có → mở lại session

**Observed in runtime** · 3 bước · 3 click

- Bắt đầu với sample đang có Codex ở Needs input [waiting](screenshots/06-agents/07-waiting-dark.png).
- Mục tiêu là đóng tab và trở lại công việc.
- Nhập lại, lựa chọn và xác nhận — chọn Detach khi đóng tab, bấm đúng agent đang chờ. Không nhập lại project hay lệnh CLI.
- Kết quả — tab gắn lại vào session còn tồn tại. Not reproduced đối với khôi phục cuộc trò chuyện khi tiến trình đã mất.

```mermaid
flowchart LR
  N0["sample"] --> N1["Close"] --> N2["Detach"] --> N3["Agents"] --> N4["Codex"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm Close trên tab Codex | 1 | [detach-dialog](screenshots/06-agents/08-detach-dialog-dark.png) |
| 2 | Bấm Detach | 1 | [detached](screenshots/06-agents/09-detached-dark.png) |
| 3 | Bấm Codex – Needs input | 1 | [reattached](screenshots/06-agents/10-reattached-dark.png) |

## 5. Đổi Terminal font

**Observed in runtime** · 4 bước · 3 click

- Bắt đầu với Home ở App scope.
- Mục tiêu là chọn font khác.
- Nhập lại, lựa chọn và xác nhận — chọn Cascadia Code, không có Apply. Reset group mở [reset](screenshots/04-settings/53-reset-dark.png).
- Kết quả — giá trị mới hiện ngay. Tên trong menu không chứng minh font có trên OS.

```mermaid
flowchart LR
  N0["Settings"] --> N1["Terminal"] --> N2["Terminal font"] --> N3["Cascadia Code"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Nhấn Ctrl+, | 0 | [settings-appearance-app-01](screenshots/04-settings/01-settings-appearance-app-01-dark.png) |
| 2 | Bấm Terminal | 1 | [settings-terminal-app-01](screenshots/04-settings/03-settings-terminal-app-01-dark.png) |
| 3 | Bấm Terminal font | 1 | [font-menu](screenshots/04-settings/51-font-menu-dark.png) |
| 4 | Chọn Cascadia Code | 1 | [font-changed](screenshots/04-settings/52-font-changed-dark.png) |

## 6. Ghi đè History suggestions

**Observed in runtime** · 6 bước · 5 click

- Bắt đầu với Lab kế thừa App.
- Mục tiêu là đổi riêng một host.
- Nhập lại, lựa chọn và xác nhận — chọn Lab, bật Override trước khi bấm công tắc. Không nhập lại, không có Apply.
- Kết quả — hiện Overridden for Lab và Use app value. Appearance & preferences vẫn chỉ sửa được ở App.

```mermaid
flowchart LR
  N0["Settings"] --> N1["Settings scope"] --> N2["Lab"] --> N3["Terminal"] --> N4["Override"] --> N5["History suggestions"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Ctrl+, | 0 | [scope-app](screenshots/04-settings/40-scope-app-dark.png) |
| 2 | Bấm Settings scope | 1 | [scope-list](screenshots/04-settings/41-scope-list-dark.png) |
| 3 | Chọn Lab | 1 | [scope-lab](screenshots/04-settings/42-scope-lab-dark.png) |
| 4 | Bấm Terminal | 1 | [scope-inherited](screenshots/04-settings/43-scope-inherited-dark.png) |
| 5 | Bấm Override for Lab cạnh History suggestions | 1 | [override-enabled](screenshots/04-settings/44-override-enabled-dark.png) |
| 6 | Bấm History suggestions | 1 | [settings-terminal-host-01](screenshots/04-settings/23-settings-terminal-host-01-dark.png) |

## 7. Đổi Default runtime

**Observed in runtime** · 5 bước · 4 click

- Bắt đầu với Home, mặc định Plain terminal.
- Mục tiêu là đổi runtime cho agent SSH mới.
- Nhập lại, lựa chọn và xác nhận — chọn tmux và xác nhận Apply. Không nhập lệnh cài.
- Kết quả — mất thanh chờ Apply. Verified from source only về hiệu lực trên phiên mới, xem inventory.

```mermaid
flowchart LR
  N0["Settings"] --> N1["Agents & sessions"] --> N2["Default runtime"] --> N3["tmux"] --> N4["Apply"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Nhấn Ctrl+, | 0 | [settings-appearance-app-01](screenshots/04-settings/01-settings-appearance-app-01-dark.png) |
| 2 | Bấm Agents & sessions | 1 | [settings-agents-app-01](screenshots/04-settings/05-settings-agents-app-01-dark.png) |
| 3 | Bấm Default runtime | 1 | [runtime-menu](screenshots/04-settings/56-runtime-menu-dark.png) |
| 4 | Chọn tmux | 1 | [runtime-pending](screenshots/04-settings/57-runtime-pending-dark.png) |
| 5 | Bấm Apply | 1 | [runtime-apply](screenshots/04-settings/58-runtime-apply-dark.png) |

## 8. Mở agent

**Observed in runtime** · 3 bước · 3 click

- Bắt đầu với host demo đã preflight [connected](screenshots/06-agents/01-connected-dark.png).
- Mục tiêu là mở Codex ở sample.
- Nhập lại, lựa chọn và xác nhận — chọn project và CLI, không đổi Launch mode hay nhập lại thông tin đăng nhập.
- Kết quả — có tab Codex. Trạng thái sau đó do fixture phát, xem [working](screenshots/06-agents/06-working-dark.png), [waiting](screenshots/06-agents/07-waiting-dark.png), [completed](screenshots/06-agents/11-completed-dark.png), [failed](screenshots/06-agents/12-failed-dark.png).

```mermaid
flowchart LR
  N0["sample"] --> N1["New tab"] --> N2["Codex"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm sample | 1 | [project](screenshots/06-agents/02-project-dark.png) |
| 2 | Bấm New tab | 1 | [launcher](screenshots/06-agents/03-launcher-dark.png) |
| 3 | Chọn Codex | 1 | [agent-started](screenshots/06-agents/04-agent-started-dark.png) |

## 9. Upload qua SFTP

**Observed in runtime** · 6 bước · 6 click

- Bắt đầu với Archive đã lưu, chưa duyệt thư mục đích.
- Mục tiêu là đưa notes.txt từ Source đến Destination và xem hàng đợi.
- Nhập lại, lựa chọn và xác nhận — chọn file và chiều sao chép. Không hỏi mật khẩu hay ghi đè ở lượt đầu.
- Kết quả — thấy notes.txt ở đích và mở Transfers.

```mermaid
flowchart LR
  N0["Archive"] --> N1["Files"] --> N2["Connect to browse"] --> N3["Source"] --> N4["Copy"] --> N5["Transfers"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm More actions for Archive | 1 | [files-menu](screenshots/07-files/01-files-menu-dark.png) |
| 2 | Chọn Files | 1 | [sftp-offline](screenshots/07-files/02-sftp-offline-dark.png) |
| 3 | Bấm Connect to browse | 1 | [sftp-ready](screenshots/07-files/03-sftp-ready-dark.png) |
| 4 | Bấm notes.txt ở Source | 1 | [upload-selection](screenshots/07-files/04-upload-selection-dark.png) |
| 5 | Bấm Copy selected to Destination | 1 | [upload-result](screenshots/07-files/05-upload-result-dark.png) |
| 6 | Bấm Transfers | 1 | [transfer-queue](screenshots/07-files/06-transfer-queue-dark.png) |

## 10. Xử lý trùng tên

**Observed in runtime** · 5 bước · 5 click

- Bắt đầu với Transfers còn mở sau luồng 9 [transfer-queue](screenshots/07-files/06-transfer-queue-dark.png).
- Mục tiêu là giữ cả hai bản.
- Nhập lại, lựa chọn và xác nhận — gửi lại lựa chọn gồm notes.txt, chọn Keep both all và xác nhận Continue. Không nhập tên mới.
- Kết quả — Destination cập nhật sau xử lý xung đột.

```mermaid
flowchart LR
  N0["Transfers"] --> N1["Selection"] --> N2["Copy"] --> N3["Resolve name conflicts"] --> N4["Keep both all"] --> N5["Continue"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm Transfers để đóng hàng đợi | 1 | [upload-result](screenshots/07-files/05-upload-result-dark.png) |
| 2 | Ctrl+click photos để thêm vào lựa chọn | 1 | [second-selection](screenshots/07-files/07-second-selection-dark.png) |
| 3 | Bấm Copy selected to Destination | 1 | [conflict](screenshots/07-files/08-conflict-dark.png) |
| 4 | Bấm Keep both all | 1 | [keep-both](screenshots/07-files/09-keep-both-dark.png) |
| 5 | Bấm Continue | 1 | [conflict-result](screenshots/07-files/10-conflict-result-dark.png) |

## 11. Làm việc tiếp sau mất kết nối

**Observed in runtime** · 3 bước · 2 click

- Bắt đầu với shell Build lab [build-shell](screenshots/02-hosts/22-build-shell-dark.png).
- Mục tiêu là có lại terminal dùng được.
- Nhập lại, lựa chọn và xác nhận — drop là lệnh mô phỏng của fixture. Thử Reconnect host, rồi chọn New terminal khi kiểm tra thất bại. Không có prompt đăng nhập bổ sung.
- Kết quả — tab mới có dấu nhắc, tab cũ giữ màn hình cache. **Not reproduced** đối với nối lại chính phiên cũ.

```mermaid
flowchart LR
  N0["Shell"] --> N1["Reconnecting"] --> N2["Check failed"] --> N3["New terminal"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Gõ drop và Enter trong fixture | 0 | [reconnect-offline](screenshots/02-hosts/30-reconnect-offline-dark.png) |
| 2 | Bấm Reconnect host | 1 | [reconnect-check](screenshots/02-hosts/31-reconnect-check-dark.png) |
| 3 | Bấm New terminal | 1 | [reconnect-terminal](screenshots/02-hosts/32-reconnect-terminal-dark.png) |

## 12. Tìm và dùng lại lệnh

**Observed in runtime** · 5 bước · 2 click

- Bắt đầu với vault giả đã mở và có hai lệnh [history-origin](screenshots/10-history/01-history-origin-dark.png).
- Mục tiêu là đưa lệnh cũ trở lại dòng nhập.
- Nhập lại, lựa chọn và xác nhận — nhập audit một lần. Chọn Show output rồi Put on input line, cần Enter để chạy.
- Kết quả — đã gửi lại lệnh. Ảnh trước Enter phân biệt chèn lệnh với thực thi.

```mermaid
flowchart LR
  N0["History"] --> N1["Search"] --> N2["Show output"] --> N3["Put on input line"] --> N4["Enter"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Ctrl+Shift+R | 0 | [history-list](screenshots/10-history/02-history-list-dark.png) |
| 2 | Nhập audit | 0 | [history-search](screenshots/10-history/03-history-search-dark.png) |
| 3 | Bấm Show output | 1 | [history-output](screenshots/10-history/04-history-output-dark.png) |
| 4 | Bấm Put on input line | 1 | [history-reuse](screenshots/10-history/05-history-reuse-dark.png) |
| 5 | Nhấn Enter để chạy lại, ảnh kế tiếp khi mở palette ở luồng 13 | 0 | [palette-start](screenshots/10-history/06-palette-start-dark.png) |

## 13. Ghi và tìm lại bản ghi

**Observed in runtime** · 11 bước · 1 click

- Bắt đầu với Local shell có vault đã mở.
- Mục tiêu là ghi một lệnh rồi phát lại.
- Nhập lại, lựa chọn và xác nhận — nhập lại cùng tên lệnh palette để dừng, sau đó tìm Recordings. Chọn bản ghi bằng Play, không xuất file.
- Kết quả — Session logs mở player của bản ghi trong bộ nhớ.

```mermaid
flowchart LR
  N0["Palette"] --> N1["Record"] --> N2["Shell"] --> N3["Palette"] --> N4["Stop"] --> N5["Recordings"] --> N6["Session logs"] --> N7["Play"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Ctrl+Shift+P | 0 | [palette-start](screenshots/10-history/06-palette-start-dark.png) |
| 2 | Nhập Record this pane, or stop recording it | 0 | [command-start](screenshots/10-history/07-command-start-dark.png) |
| 3 | Enter | 0 | [recording](screenshots/10-history/08-recording-dark.png) |
| 4 | Gõ echo release demo và Enter | 0 | [recording-output](screenshots/10-history/09-recording-output-dark.png) |
| 5 | Ctrl+Shift+P | 0 | [palette-stop](screenshots/10-history/10-palette-stop-dark.png) |
| 6 | Nhập Record this pane, or stop recording it | 0 | [command-stop](screenshots/10-history/11-command-stop-dark.png) |
| 7 | Enter | 0 | [recording-stopped](screenshots/10-history/12-recording-stopped-dark.png) |
| 8 | Ctrl+Shift+P | 0 | [palette-logs](screenshots/10-history/13-palette-logs-dark.png) |
| 9 | Nhập Recordings: play back recorded sessions | 0 | [command-logs](screenshots/10-history/14-command-logs-dark.png) |
| 10 | Enter | 0 | [session-logs](screenshots/10-history/15-session-logs-dark.png) |
| 11 | Bấm Play | 1 | [player](screenshots/10-history/16-player-dark.png) |

## 14. Tùy chỉnh phím tắt

**Observed in runtime** · 4 bước · 2 click

- Bắt đầu với Home và keymap mặc định.
- Mục tiêu là gán tổ hợp cho New local terminal.
- Nhập lại, lựa chọn và xác nhận — nhập tổ hợp một lần. Thử lại trên Close tab cho thấy [shortcut-conflict](screenshots/04-settings/63-shortcut-conflict-dark.png) và [shortcut-reserved](screenshots/04-settings/64-shortcut-reserved-dark.png) khi thử Ctrl+R.
- Kết quả — hàng New local terminal hiển thị Ctrl+Alt+N.

```mermaid
flowchart LR
  N0["Settings"] --> N1["Keyboard shortcuts"] --> N2["Edit"] --> N3["Ctrl+Alt+N"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Nhấn Ctrl+, | 0 | [settings-appearance-app-01](screenshots/04-settings/01-settings-appearance-app-01-dark.png) |
| 2 | Bấm Keyboard shortcuts | 1 | [settings-shortcuts-app-01](screenshots/04-settings/08-settings-shortcuts-app-01-dark.png) |
| 3 | Bấm Edit shortcut for New local terminal | 1 | [shortcut-edit](screenshots/04-settings/61-shortcut-edit-dark.png) |
| 4 | Nhấn Ctrl+Alt+N | 0 | [shortcut-saved](screenshots/04-settings/62-shortcut-saved-dark.png) |

## 15. Đổi Scrollback lines

**Observed in runtime** · 5 bước · 2 click

- Bắt đầu với Home, giá trị 10000.
- Mục tiêu là thay giới hạn buffer trong Terminal.
- Nhập lại, lựa chọn và xác nhận — nhập 24000, Tab chuyển focus, Apply xác nhận. Discard ở lượt khác trả về [settings-terminal-app-01](screenshots/04-settings/03-settings-terminal-app-01-dark.png).
- Kết quả — không còn thay đổi chờ lưu. Verified from source only về buffer của pane mới.

```mermaid
flowchart LR
  N0["Settings"] --> N1["Terminal"] --> N2["Scrollback lines"] --> N3["Apply"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Nhấn Ctrl+, | 0 | [settings-appearance-app-01](screenshots/04-settings/01-settings-appearance-app-01-dark.png) |
| 2 | Bấm Terminal | 1 | [settings-terminal-app-01](screenshots/04-settings/03-settings-terminal-app-01-dark.png) |
| 3 | Nhập 24000 vào Scrollback lines | 0 | [scrollback-edit](screenshots/04-settings/70-scrollback-edit-dark.png) |
| 4 | Nhấn Tab | 0 | [scrollback-edit](screenshots/04-settings/70-scrollback-edit-dark.png) |
| 5 | Bấm Apply | 1 | [scrollback-apply](screenshots/04-settings/72-scrollback-apply-dark.png) |

## 16. Check environment → hướng dẫn cài

**Observed in runtime** · 7 bước · 4 click

- Bắt đầu với Home, This computer chưa kiểm tra.
- Mục tiêu là tìm runtime và xem bước cài.
- Nhập lại, lựa chọn và xác nhận — chọn kiểm tra và mở hướng dẫn, không nhập lệnh, không xác nhận cài.
- Kết quả — chỉ có hướng dẫn cài thủ công trong trường hợp này.

```mermaid
flowchart LR
  N0["Terminal"] --> N1["Check environment"] --> N2["Environment"] --> N3["Missing agents"] --> N4["Install Herdr Core"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Nhấn Ctrl+, | 0 | [settings-appearance-app-01](screenshots/04-settings/01-settings-appearance-app-01-dark.png) |
| 2 | Bấm Terminal | 1 | [settings-terminal-app-01](screenshots/04-settings/03-settings-terminal-app-01-dark.png) |
| 3 | Bấm Check environment và chờ kết quả | 1 | [environment](screenshots/04-settings/68-environment-dark.png) |
| 4 | Cuộn đến cuối Environment | 0 | [environment-results](screenshots/04-settings/75-environment-results-dark.png) |
| 5 | Bấm 2 agents not installed | 1 | [missing-agents](screenshots/04-settings/76-missing-agents-dark.png) |
| 6 | Nhấn Esc | 0 | [environment-results](screenshots/04-settings/75-environment-results-dark.png) |
| 7 | Bấm Install Herdr Core | 1 | [install-confirm](screenshots/04-settings/76-install-confirm-dark.png) |

## 17. Thêm project

**Observed in runtime** · 3 bước · 2 click

- Bắt đầu với This computer trong workspace.
- Mục tiêu là mở thư mục giả lập.
- Nhập lại, lựa chọn và xác nhận — điền đường dẫn và tên rồi xác nhận Add project, không chọn lại shell.
- Kết quả — Atlas xuất hiện cùng Files trong Inspector.

```mermaid
flowchart LR
  N0["This computer"] --> N1["Add project"] --> N2["Folder and Name"] --> N3["Atlas"]
```

| Bước | Thao tác | Click | Ảnh |
|---:|---|---:|---|
| 1 | Bấm Add project on This computer | 1 | [project-add](screenshots/05-projects/03-project-add-dark.png) |
| 2 | Điền Folder /demo và Name Atlas | 0 | [project-ready](screenshots/05-projects/04-project-ready-dark.png) |
| 3 | Bấm Add project | 1 | [files-tree](screenshots/08-inspector/01-files-tree-dark.png) |
