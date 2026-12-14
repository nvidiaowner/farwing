use super::*;
use farwing_protocol::caps;

impl DeviceTool {
    pub(super) fn capability(self) -> &'static str {
        match self {
            Self::Files => caps::FILES,
            Self::Ports => caps::PORTS,
        }
    }
}

impl DeviceCenterApp {
    pub(super) fn open_tool(&mut self, id: &str, tool: DeviceTool) {
        let Some(list) = &self.devices else { return };
        let Ok(device) = list.with_capability(id, tool.capability()) else { return };
        let command = GuiCommand::OpenTool {
            tool,
            generation: self.login_generation,
            device: device.clone(),
            options: self.media,
        };
        if self.worker.commands.send(command).is_err() {
            self.status = StatusMessage::error(match tool {
                DeviceTool::Files => t().settings.cant_open_file_transfer,
                DeviceTool::Ports => t().settings.cant_open_port_forwarding,
            });
        }
    }
}
