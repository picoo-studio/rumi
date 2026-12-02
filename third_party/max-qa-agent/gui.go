package agent

import "embed"

//go:embed gui/index.html gui/workspace.html gui/styles.css gui/sessions.mjs gui/workspace.mjs gui/shared.mjs gui/protocol.mjs gui/render.mjs gui/qa.mjs gui/vendor/marked.mjs gui/vendor/marked.LICENSE
var GUI embed.FS
