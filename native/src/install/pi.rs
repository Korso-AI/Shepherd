use super::*;
impl Plan<'_> {
    pub(super) fn pi(&mut self, src: Option<&str>) -> io::Result<String> {
        let body = r#"import { spawnSync } from "node:child_process";
export default function shepherd(pi) {
  pi.on("before_agent_start", (event, ctx) => {
    const result = spawnSync(BINARY, ["inbox-hook", "pi"], {
      input: JSON.stringify({ cwd: ctx.cwd, systemPrompt: event.systemPrompt }),
      encoding: "utf8", timeout: 5000, windowsHide: true
    });
    if (result.status === 0 && result.stdout.trim()) {
      try { return JSON.parse(result.stdout); }
      catch { console.warn("Shepherd returned invalid hook output"); }
    }
  });
}
"#
        .replace("BINARY", &serde_json::to_string(&self.bin)?);
        // Only the exact 0.11.4 extension bundle or our own template is safe to replace.
        if let Some(old) = src
            && old != body
            && format!("{:x}", Sha256::digest(old.as_bytes()))
                != "0ea051ad026d36a27c6dbdec65384faec898499669e445c8c55232bbac31fe92"
            && !old
                .split_once("spawnSync(")
                .and_then(|(_, rest)| rest.split_once(", ["))
                .and_then(|(arg, _)| serde_json::from_str::<String>(arg).ok())
                .is_some_and(|path| {
                    native(&path, &self.bin)
                        && old.replace(&json!(path).to_string(), &json!(self.bin).to_string())
                            == body
                })
        {
            self.conflict("existing Pi extension");
            return Ok(old.into());
        }
        Ok(body)
    }
}
