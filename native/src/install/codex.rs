use super::*;
use toml_edit::{Array, DocumentMut, Item, Table, value};

fn set(item: &mut Item, mut new: Item) {
    if item.as_str().is_some() && item.as_str() == new.as_str() {
        return;
    }
    if let (Some(old), Some(next)) = (item.as_value(), new.as_value_mut()) {
        *next.decor_mut() = old.decor().clone();
    }
    *item = new;
}

impl Plan<'_> {
    fn convert_legacy(&self, group: &mut Table) -> bool {
        const MARKER: &str =
            "# Added by Shepherd: delivers teammate announcements to the agent. Remove to disable.";
        let prefix = group
            .decor()
            .prefix()
            .and_then(|p| p.as_str())
            .unwrap_or("");
        if group.len() != 1 || prefix.lines().last() != Some(MARKER) {
            return false;
        }
        let Some(argv) = group.get("command").and_then(Item::as_array) else {
            return false;
        };
        // Removing the command would also remove comments on its key or value.
        if argv.to_string().contains('#')
            || group
                .key("command")
                .and_then(|k| k.leaf_decor().prefix())
                .and_then(|p| p.as_str())
                .is_some_and(|p| p.contains('#'))
        {
            return false;
        }
        let script = self.home.join(".shepherd/hooks/shepherd-inbox-hook.mjs");
        let args = argv
            .iter()
            .map(|v| v.as_str().unwrap_or(""))
            .collect::<Vec<_>>();
        let npm = matches!(args.as_slice(),["npx","-y",p,"shepherd-inbox-hook"] if package(p));
        let cached = matches!(args.as_slice(),["node",p] if Path::new(p)==script);
        if !npm && !cached {
            return false;
        }
        group.remove("command");
        let mut handler = Table::new();
        handler["type"] = value("command");
        handler["command"] = value(&self.hook);
        handler["timeout"] = value(20);
        let mut handlers = toml_edit::ArrayOfTables::new();
        handlers.push(handler);
        group["hooks"] = Item::ArrayOfTables(handlers);
        true
    }

    pub(super) fn codex(&mut self, src: Option<&str>) -> io::Result<String> {
        let raw = src.unwrap_or("");
        let mut doc = raw.parse::<DocumentMut>().map_err(|_| invalid())?;
        let servers = doc
            .entry("mcp_servers")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(invalid)?;
        let exists = servers.contains_key("shepherd");
        let server = servers
            .entry("shepherd")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(invalid)?;
        let args = server
            .get("args")
            .map(|a| {
                a.as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|v| v.as_str().ok_or_else(invalid))
                    .collect::<io::Result<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        if exists
            && !managed(
                server.get("command").and_then(Item::as_str).unwrap_or(""),
                &args,
                &self.bin,
            )
        {
            self.conflict("custom MCP command");
            return Ok(raw.into());
        }
        if server
            .get("args")
            .and_then(Item::as_array)
            .is_some_and(|argv| {
                let mut content = argv.clone();
                content.decor_mut().clear();
                content.to_string().contains('#')
            })
        {
            self.conflict("commented MCP arguments");
            return Ok(raw.into());
        }
        self.upgrading = native(
            server.get("command").and_then(Item::as_str).unwrap_or(""),
            &self.bin,
        );
        self.disabled |= server
            .get("env")
            .and_then(|e| e.get("SHEPHERD_NO_AUTO_HOOKS"))
            .and_then(Item::as_str)
            == Some("1");
        server
            .entry("env")
            .or_insert(value(toml_edit::InlineTable::new()))
            .as_table_like_mut()
            .ok_or_else(invalid)?
            .entry("PROGRAM")
            .or_insert(value("codex"));
        set(
            server.entry("command").or_insert(Item::None),
            value(&self.bin),
        );
        set(
            server.entry("args").or_insert(Item::None),
            value(["mcp"].into_iter().collect::<Array>()),
        );
        if self.disabled
            || doc
                .get("features")
                .and_then(|f| f.get("hooks"))
                .and_then(Item::as_bool)
                == Some(false)
        {
            return Ok(doc.to_string());
        }
        self.codex_hooks(doc, raw)
    }

    fn codex_hooks(&mut self, mut doc: DocumentMut, raw: &str) -> io::Result<String> {
        let events = ["UserPromptSubmit", "SessionStart", "PreToolUse"];
        let mut found = false;
        let mut custom = false;

        for event in events {
            if let Some(items) = doc
                .get_mut("hooks")
                .and_then(|h| h.get_mut(event))
                .and_then(Item::as_array_of_tables_mut)
            {
                for group in items.iter_mut() {
                    if let Some(handlers) = group
                        .get_mut("hooks")
                        .and_then(Item::as_array_of_tables_mut)
                    {
                        for handler in handlers.iter_mut() {
                            let Some(cmd) = handler.get_mut("command") else {
                                continue;
                            };
                            let Some(text) = cmd.as_str() else { continue };
                            if self.owned(text) {
                                set(cmd, value(&self.hook));
                                found = true;
                            } else if text.contains("shepherd-inbox-hook")
                                || text.contains("inbox-hook ")
                            {
                                custom = true;
                            }
                        }
                    }
                }
            }
        }
        if custom {
            self.conflict("custom hook");
            if !found {
                return Ok(doc.to_string());
            }
        }
        // npm appends canonical handlers alongside the original dormant group.
        // Only promote an old command if it is the sole Shepherd installation.
        let legacy = !found
            && doc
                .get_mut("hooks")
                .and_then(|h| h.get_mut("UserPromptSubmit"))
                .and_then(Item::as_array_of_tables_mut)
                .is_some_and(|groups| groups.iter_mut().any(|g| self.convert_legacy(g)));
        if !found && !legacy {
            if raw.contains("shepherd-inbox-hook") || raw.contains("inbox-hook ") {
                self.conflict("custom hook");
                return Ok(doc.to_string());
            }
            if !self.fresh()? {
                return Ok(doc.to_string());
            }
        }
        doc.entry("features")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(invalid)?
            .entry("hooks")
            .or_insert(value(true));
        let mut out = doc.to_string();
        if !found {
            for event in events.into_iter().skip(usize::from(legacy)) {
                let matcher = if event == "PreToolUse" {
                    "matcher = \"*\"\n"
                } else {
                    ""
                };
                let cmd = serde_json::to_string(&self.hook)?;
                out.push_str(&format!("\n[[hooks.{event}]]\n{matcher}[[hooks.{event}.hooks]]\ntype = \"command\"\ncommand = {cmd}\ntimeout = 20\n"));
            }
        }
        out.parse::<DocumentMut>().map_err(|_| invalid())?;
        Ok(out)
    }
}
