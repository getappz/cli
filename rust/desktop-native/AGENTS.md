# Native desktop development

Before adding any custom desktop-client code, check the Craft repositories for an existing implementation, reusable crate, widget, or platform integration. Start with Craft Anything, craft-libs, and PhotoCraft. Reuse a compatible implementation when it fits. When custom code is needed, record which paths or symbols you checked and the specific gap in the change description.

Keep migration decisions and handoffs in project files. Do not use Engram.

Every desktop screen must render in native egui. Use the existing Electron client as the behavior reference, including action order, defaults, permission checks, failure recovery, and resulting server state. The separate server migration owns backend implementation.
