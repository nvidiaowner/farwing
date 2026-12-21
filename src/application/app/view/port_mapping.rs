use super::*;
use crate::i18n::t;
use farwing_protocol::caps;

#[derive(Clone, Copy)]
pub(super) enum DeviceTool {
    Files,
    Ports,
    Terminal,
}

impl DeviceTool {
    pub(super) fn capability(self) -> &'static str {
        match self {
            Self::Files => caps::FILES,
            Self::Ports => caps::PORTS,
            Self::Terminal => caps::CONTROL,
        }
    }
}

impl DeviceCenterApp {
    pub(super) fn open_tool(&mut self, id: String, tool: DeviceTool) {
        match tool {
            DeviceTool::Files => self.open_file_transfer(id),
            DeviceTool::Ports => self.open_port_mapping(id),
            DeviceTool::Terminal => self.open_terminal(id),
        }
    }
    pub(in crate::application::app) fn open_terminal(&mut self, id: String) {
        if self.logout_pending {
            return;
        }
        let Some(device) = self
            .devices
            .as_ref()
            .and_then(|list| list.with_capability(&id, farwing_protocol::caps::CONTROL).ok())
            .cloned()
        else {
            return;
        };
        if self
            .devices
            .as_ref()
            .is_some_and(|list| list.current_device.device_id == id)
        {
            return;
        }
        if self
            .worker
            .commands
            .send(GuiCommand::Terminal {
                generation: self.login_generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.status = StatusMessage::error(t().settings.cant_open_terminal);
        }
    }
    pub(in crate::application::app) fn open_file_transfer(&mut self, id: String) {
        if self.logout_pending {
            return;
        }
        let Some(device) = self
            .devices
            .as_ref()
            .and_then(|list| list.with_capability(&id, farwing_protocol::caps::FILES).ok())
            .cloned()
        else {
            return;
        };
        if self
            .worker
            .commands
            .send(GuiCommand::Files {
                generation: self.login_generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.status = StatusMessage::error(t().settings.cant_open_file_transfer);
        }
    }
    pub(in crate::application::app) fn open_port_mapping(&mut self, id: String) {
        if self.logout_pending {
            return;
        }
        let Some(device) = self
            .devices
            .as_ref()
            .and_then(|list| list.with_capability(&id, farwing_protocol::caps::PORTS).ok())
            .cloned()
        else {
            return;
        };
        if self
            .worker
            .commands
            .send(GuiCommand::Ports {
                generation: self.login_generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.status = StatusMessage::error(t().settings.cant_open_port_forwarding);
        }
    }
}
