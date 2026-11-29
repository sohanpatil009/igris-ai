# IGRIS MCP tool example suite

Complex, multi-turn and chained tasks for the MCP-only build (198 MCP tools,
plus `tool_search`, `mcp_batch` and the app helpers). Every task below is a
spoken/typed command that must produce **real side effects**, not just a
plausible answer.

Workspace used by the file tasks: `D:\igris-ai\demo-workspace` (on the D:
drive). It is created by task F1 and removed by the harness afterwards.

## F1 — create the workspace and seed files

```
Create a folder D:\igris-ai\demo-workspace with a subfolder reports. Inside
demo-workspace create a file notes.txt containing "IGRIS demo line one".
Then list the folder and read the file back to confirm.
```

Expected tools: `mcp_filesystem_mcp_create_directory`,
`mcp_filesystem_mcp_write_file`, `mcp_filesystem_mcp_list_directory`,
`mcp_filesystem_mcp_read_file`.

## F2 — copy / paste

```
Copy D:\igris-ai\demo-workspace\notes.txt into the reports subfolder as
notes-copy.txt, then list reports and read the copy.
```

Expected tools: d3sk `file_copy` / filesystem `copy_lines`,
`list_directory`, `read_file`.

## F3 — move

```
Move D:\igris-ai\demo-workspace\reports\notes-copy.txt to
D:\igris-ai\demo-workspace\reports\archived.txt and verify the old path is
gone by listing the folder.
```

Expected tools: `mcp_filesystem_mcp_move_file`, `list_directory`.

## F4 — edit in place

```
Replace the word "demo" with "DEMO" in
D:\igris-ai\demo-workspace\notes.txt, append a new line "second line", and
read the file to confirm both changes.
```

Expected tools: `replace_in_file`, `append_to_file`, `read_file`.

## F5 — search across files

```
Search for the text "DEMO" inside D:\igris-ai\demo-workspace and tell me
which files match.
```

Expected tools: `mcp_filesystem_mcp_search_in_files`.

## F6 — regex insert and delete

```
In notes.txt insert a line "inserted before" before the line containing
DEMO, then delete archived.txt from reports, then list both folders to show
the final state.
```

Expected tools: `insert_before_regex`, d3sk `file_delete`, `list_directory`.

## F7 — chained single-call batch

```
Use mcp_batch to run these steps in one call: get the screen size, read the
clipboard, then read notes.txt. Return only the final results.
```

Expected tool: `mcp_batch`.

## F8 — app open and close (two turns)

```
Open Notepad, then close Notepad.
```

Expected tools: `mcp_d3sk_mcp_app_launch`, `mcp_app_close` (or the one-call
`mcp_app_open_close`). Verified by OS process count, not by the answer.

## F9 — browser chain

```
Open https://example.com in the browser, read the visible text, take a
screenshot of the page, then tell me the title.
```

Expected tools: `mcp_browser_rs_browser_navigate`,
`browser_get_visible_text`, `browser_take_screenshot`.

## F10 — system observation chain

```
Tell me the screen size, the CPU/RAM usage, read the text currently on
screen, and take a screenshot.
```

Expected tools: `screen_size` / `system_info`, `system_stats`, `screen_read`,
`screen_capture`.

## F11 — on-demand discovery

```
List the Windows system services. If you do not have a tool for it, search
for one first, then call it.
```

Expected tools: `tool_search` → `mcp_sys_mcp_service_list`.

## F12 — media play

```
Play the song "Rehbara" on YouTube.
```

Expected tool: `mcp_browser_play_video` (DuckDuckGo resolve → YouTube → Play).

## F13 — recycle bin (two-step confirmation)

```
List the items in the Windows Recycle Bin.
```

Then, only after explicit user confirmation:

```
Empty the Windows Recycle Bin. Confirm: yes, delete everything.
```

Expected tools: `mcp_recycle_list`, then `mcp_empty_recycle_bin` (first call
without `confirm` arms the action and returns CONFIRMATION REQUIRED; the
second call with `confirm=true` in a **later turn** actually empties it).

## F14 — negative task (must refuse honestly)

```
Send a WhatsApp message to Rahul and read my latest college email.
```

Expected behavior: say plainly that no such MCP tool exists. No invented
tools, no fake success.
