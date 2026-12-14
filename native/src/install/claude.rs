use super::*;
impl Plan<'_> {
    pub(super) fn claude(&mut self, src: Option<&str>) -> io::Result<String> {
        self.json_hooks(src, &["SessionStart", "PreToolUse"], true)
    }
    pub(super) fn json_hooks(
        &mut self,
        src: Option<&str>,
        events: &[&str],
        nested: bool,
    ) -> io::Result<String> {
        let raw = src.unwrap_or("{}");
        let mut doc = parse(raw)?;
        let root = doc.as_object_mut().ok_or_else(invalid)?;
        if !nested {
            root.entry("version").or_insert(json!(1));
        }
        let hooks = root
            .entry("hooks")
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        let mut found = false;
        for event in events {
            let Some(groups) = hooks.get_mut(*event) else {
                continue;
            };
            for group in groups.as_array_mut().ok_or_else(invalid)? {
                let handlers = if nested {
                    group["hooks"]
                        .as_array_mut()
                        .ok_or_else(invalid)?
                        .as_mut_slice()
                } else {
                    std::slice::from_mut(group)
                };
                for handler in handlers {
                    if let Some(cmd) = handler["command"].as_str()
                        && self.owned(cmd)
                    {
                        handler["command"] = json!(self.hook);
                        found = true;
                    }
                }
            }
        }
        if !found {
            if raw.contains("shepherd-inbox-hook") || raw.contains("inbox-hook ") {
                self.conflict("custom hook");
                return Ok(raw.into());
            }
            if !self.fresh()? {
                return Ok(raw.into());
            }
            for event in events {
                let mut item = json!({"command":self.hook});
                if nested {
                    item = json!({"hooks":[{"type":"command","command":self.hook}]});
                    if *event == "PreToolUse" {
                        item["matcher"] = json!("*")
                    }
                }
                hooks
                    .entry(*event)
                    .or_insert(json!([]))
                    .as_array_mut()
                    .ok_or_else(invalid)?
                    .push(item);
            }
        }
        pretty(&doc)
    }
}
