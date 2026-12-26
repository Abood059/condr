//! Embedded Lua bootstrap injected into the headless Neovim process at startup.
//!
//! Instead of attaching a full TUI grid (`nvim_ui_attach`), Condr drives Neovim as a
//! headless data/editing engine and receives structured RPC notifications for line
//! deltas, mode/cursor changes, LSP diagnostics, completion, hover, and `acwrite` saves.

pub(crate) const CONDR_LUA_BOOTSTRAP: &str = r#"
local api = vim.api
local condr = {}
_G.condr = condr

condr.buffers = {}
condr.reloading = {}

local function notify(event, payload)
  vim.rpcnotify(0, event, payload)
end

local function normalize_mode()
  local m = api.nvim_get_mode().mode or "n"
  local head = m:sub(1, 1)
  if head == "n" then return "normal"
  elseif head == "i" then return "insert"
  elseif head == "v" or head == "V" or m == "\22" then return "visual"
  elseif head == "R" then return "replace"
  elseif head == "c" then return "command"
  else return m
  end
end

local function cursor_pos(bufnr)
  local win = vim.fn.bufwinid(bufnr)
  if win ~= -1 and api.nvim_win_is_valid(win) then
    local pos = api.nvim_win_get_cursor(win)
    return pos[1] - 1, pos[2]
  end
  return 0, 0
end

local function serialize_diagnostics(bufnr)
  local raw = vim.diagnostic.get(bufnr)
  local out = {}
  for _, d in ipairs(raw) do
    table.insert(out, {
      lnum = d.lnum or 0,
      end_lnum = d.end_lnum or d.lnum or 0,
      col = d.col or 0,
      end_col = d.end_col or d.col or 0,
      severity = d.severity or 1,
      message = d.message or "",
      source = d.source or "",
    })
  end
  return out
end

local function emit_cursor_and_mode(bufnr)
  if not api.nvim_buf_is_valid(bufnr) then return end
  local row, col = cursor_pos(bufnr)
  notify("condr_cursor", {
    bufnr = bufnr,
    mode = normalize_mode(),
    row = row,
    col = col,
    modified = api.nvim_get_option_value("modified", { buf = bufnr }),
  })
end

local augroup = api.nvim_create_augroup("CondrBridge", { clear = true })

api.nvim_create_autocmd({ "ModeChanged", "CursorMoved", "CursorMovedI" }, {
  group = augroup,
  callback = function(args)
    if condr.buffers[args.buf] then
      emit_cursor_and_mode(args.buf)
    end
  end,
})

api.nvim_create_autocmd("DiagnosticChanged", {
  group = augroup,
  callback = function(args)
    if condr.buffers[args.buf] then
      notify("condr_diagnostics", {
        bufnr = args.buf,
        diagnostics = serialize_diagnostics(args.buf),
      })
    end
  end,
})


local condr_lsp_servers = {
  rust = { cmd = { "rust-analyzer" }, markers = { "Cargo.toml", ".git" } },
  typescript = { cmd = { "typescript-language-server", "--stdio" }, markers = { "tsconfig.json", "package.json", ".git" } },
  typescriptreact = { cmd = { "typescript-language-server", "--stdio" }, markers = { "tsconfig.json", "package.json", ".git" } },
  javascript = { cmd = { "typescript-language-server", "--stdio" }, markers = { "jsconfig.json", "package.json", ".git" } },
  javascriptreact = { cmd = { "typescript-language-server", "--stdio" }, markers = { "jsconfig.json", "package.json", ".git" } },
  python = { cmd = { "pyright-langserver", "--stdio" }, markers = { "pyproject.toml", "setup.py", ".git" } },
  go = { cmd = { "gopls" }, markers = { "go.mod", ".git" } },
  c = { cmd = { "clangd" }, markers = { "compile_commands.json", ".git" } },
  cpp = { cmd = { "clangd" }, markers = { "compile_commands.json", ".git" } },
  lua = { cmd = { "lua-language-server" }, markers = { ".luarc.json", ".git" } },
}

local function is_within_root(candidate, workspace_root)
  if not candidate or candidate == "" then return false end
  if not workspace_root or workspace_root == "" then return true end
  local norm_root = workspace_root:gsub("[/\\]+$", "")
  local norm_cand = candidate:gsub("[/\\]+$", "")
  if norm_cand == norm_root then return true end
  return norm_cand:sub(1, #norm_root + 1) == norm_root .. "/"
    or norm_cand:sub(1, #norm_root + 1) == norm_root .. "\\"
end

function condr.try_start_lsp(bufnr, abs_path, workspace_root)
  if not vim.lsp or not vim.lsp.start then return end
  if #vim.lsp.get_clients({ bufnr = bufnr }) > 0 then return end
  local ft = vim.bo[bufnr].filetype
  if not ft or ft == "" then return end
  local spec = condr_lsp_servers[ft]
  if not spec then return end
  if vim.fn.executable(spec.cmd[1]) ~= 1 then return end
  local root_dir = nil
  if vim.fs and vim.fs.root then
    root_dir = vim.fs.root(abs_path, spec.markers)
  end
  if not is_within_root(root_dir, workspace_root) then
    root_dir = (workspace_root and workspace_root ~= "") and workspace_root or vim.fn.fnamemodify(abs_path, ":h")
  end
  vim.lsp.start({
    name = "condr-" .. spec.cmd[1],
    cmd = spec.cmd,
    root_dir = root_dir,
  }, { bufnr = bufnr })
end

function condr.open_buffer(abs_path, lines, workspace_root)
  local bufnr = api.nvim_create_buf(true, false)
  api.nvim_set_option_value("swapfile", false, { buf = bufnr })
  api.nvim_set_option_value("undofile", false, { buf = bufnr })
  api.nvim_set_option_value("buftype", "acwrite", { buf = bufnr })
  api.nvim_buf_set_name(bufnr, abs_path)

  condr.reloading[bufnr] = true
  api.nvim_buf_set_lines(bufnr, 0, -1, false, lines)
  api.nvim_set_option_value("modified", false, { buf = bufnr })
  condr.reloading[bufnr] = nil

  api.nvim_set_current_buf(bufnr)
  -- Trigger filetype detection and auto-attach an installed LSP server when available.
  local ok_ft, detected_ft = pcall(vim.filetype.match, { buf = bufnr, filename = abs_path })
  if ok_ft and type(detected_ft) == "string" and detected_ft ~= "" then
    pcall(api.nvim_set_option_value, "filetype", detected_ft, { buf = bufnr })
  end
  condr.buffers[bufnr] = true
  pcall(condr.try_start_lsp, bufnr, abs_path, workspace_root)

  api.nvim_buf_attach(bufnr, false, {
    on_lines = function(_, b, changedtick, firstline, lastline, new_lastline)
      if condr.reloading[b] then
        return
      end
      local changed_lines = api.nvim_buf_get_lines(b, firstline, new_lastline, false)
      local modified = api.nvim_get_option_value("modified", { buf = b })
      notify("condr_lines", {
        bufnr = b,
        changedtick = changedtick,
        firstline = firstline,
        lastline = lastline,
        lines = changed_lines,
        modified = modified,
      })
    end,
    on_detach = function(_, b)
      condr.buffers[b] = nil
    end,
  })

  -- Intercept :w so Neovim never writes directly to disk; Condr performs optimistic save.
  api.nvim_create_autocmd("BufWriteCmd", {
    group = augroup,
    buffer = bufnr,
    callback = function(args)
      local text_lines = api.nvim_buf_get_lines(args.buf, 0, -1, false)
      notify("condr_write_request", {
        bufnr = args.buf,
        lines = text_lines,
      })
    end,
  })

  local row, col = cursor_pos(bufnr)
  return {
    bufnr = bufnr,
    mode = normalize_mode(),
    row = row,
    col = col,
    diagnostics = serialize_diagnostics(bufnr),
  }
end

function condr.reload_buffer(bufnr, lines)
  if not api.nvim_buf_is_valid(bufnr) then
    return false
  end
  local row, col = cursor_pos(bufnr)
  condr.reloading[bufnr] = true
  api.nvim_buf_set_lines(bufnr, 0, -1, false, lines)
  api.nvim_set_option_value("modified", false, { buf = bufnr })
  condr.reloading[bufnr] = nil

  local line_count = math.max(1, #lines)
  local clamped_row = math.min(row + 1, line_count)
  local line_text = lines[clamped_row] or ""
  local clamped_col = math.min(col, math.max(0, #line_text - 1))
  local win = vim.fn.bufwinid(bufnr)
  if win ~= -1 and api.nvim_win_is_valid(win) then
    pcall(api.nvim_win_set_cursor, win, { clamped_row, clamped_col })
  end
  emit_cursor_and_mode(bufnr)
  return true
end

function condr.mark_saved(bufnr)
  if api.nvim_buf_is_valid(bufnr) then
    api.nvim_set_option_value("modified", false, { buf = bufnr })
    emit_cursor_and_mode(bufnr)
    return true
  end
  return false
end

function condr.get_state(bufnr)
  if not api.nvim_buf_is_valid(bufnr) then
    return nil
  end
  local row, col = cursor_pos(bufnr)
  return {
    bufnr = bufnr,
    mode = normalize_mode(),
    row = row,
    col = col,
    modified = api.nvim_get_option_value("modified", { buf = bufnr }),
    lines = api.nvim_buf_get_lines(bufnr, 0, -1, false),
    diagnostics = serialize_diagnostics(bufnr),
  }
end

function condr.request_completion(bufnr, request_id)
  if not api.nvim_buf_is_valid(bufnr) then
    notify("condr_completion", { bufnr = bufnr, request_id = request_id, items = {} })
    return
  end
  local win = vim.fn.bufwinid(bufnr)
  if win == -1 then
    notify("condr_completion", { bufnr = bufnr, request_id = request_id, items = {} })
    return
  end
  local clients = vim.lsp.get_clients({ bufnr = bufnr })
  if #clients == 0 then
    notify("condr_completion", { bufnr = bufnr, request_id = request_id, items = {} })
    return
  end
  local params = vim.lsp.util.make_position_params(win, clients[1].offset_encoding or "utf-16")
  vim.lsp.buf_request(bufnr, "textDocument/completion", params, function(err, result)
    local items = {}
    if not err and result then
      local raw_items = result.items or result
      if type(raw_items) == "table" then
        for _, item in ipairs(raw_items) do
          if type(item) == "table" and item.label then
            table.insert(items, {
              label = item.label,
              detail = item.detail or "",
              insert_text = item.insertText or item.label,
              kind = item.kind or 0,
            })
          end
        end
      end
    end
    notify("condr_completion", {
      bufnr = bufnr,
      request_id = request_id,
      items = items,
    })
  end)
end

function condr.request_hover(bufnr, request_id)
  if not api.nvim_buf_is_valid(bufnr) then
    notify("condr_hover", { bufnr = bufnr, request_id = request_id, contents = "" })
    return
  end
  local win = vim.fn.bufwinid(bufnr)
  if win == -1 then
    notify("condr_hover", { bufnr = bufnr, request_id = request_id, contents = "" })
    return
  end
  local clients = vim.lsp.get_clients({ bufnr = bufnr })
  if #clients == 0 then
    notify("condr_hover", { bufnr = bufnr, request_id = request_id, contents = "" })
    return
  end
  local params = vim.lsp.util.make_position_params(win, clients[1].offset_encoding or "utf-16")
  vim.lsp.buf_request(bufnr, "textDocument/hover", params, function(err, result)
    local text = ""
    if not err and result and result.contents then
      local lines = vim.lsp.util.convert_input_to_markdown_lines(result.contents)
      text = table.concat(lines, "\n")
    end
    notify("condr_hover", {
      bufnr = bufnr,
      request_id = request_id,
      contents = text,
    })
  end)
end

function condr.close_buffer(bufnr)
  condr.buffers[bufnr] = nil
  if api.nvim_buf_is_valid(bufnr) then
    pcall(api.nvim_buf_delete, bufnr, { force = true })
  end
end

return true
"#;
