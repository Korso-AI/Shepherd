use super::*;
impl Plan<'_> {
    pub(super) fn cursor(&mut self, src: Option<&str>) -> io::Result<String> {
        self.json_hooks(src, &["beforeSubmitPrompt"], false)
    }
}
