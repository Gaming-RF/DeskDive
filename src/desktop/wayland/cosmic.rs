//! Generated client bindings for the COSMIC protocols DeskDive uses. The XML
//! files carry their own permissive license, unlike the `cosmic-protocols` crate.
#![allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unused_imports,
    unused_variables,
    clippy::all
)]

/// Only referenced by deprecated toplevel events and requests.
pub(super) mod workspace {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("./protocols/cosmic-workspace-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("./protocols/cosmic-workspace-unstable-v1.xml");
}

pub(super) mod toplevel_info {
    use super::workspace::*;
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::ext::{foreign_toplevel_list::v1::client::*, workspace::v1::client::*};

    pub mod __interfaces {
        use super::super::workspace::__interfaces::*;
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::{
            foreign_toplevel_list::v1::client::__interfaces::*,
            workspace::v1::client::__interfaces::*,
        };
        wayland_scanner::generate_interfaces!("./protocols/cosmic-toplevel-info-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("./protocols/cosmic-toplevel-info-unstable-v1.xml");
}

pub(super) mod toplevel_management {
    use super::{toplevel_info::*, workspace::*};
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::ext::workspace::v1::client::*;

    pub mod __interfaces {
        use super::super::{toplevel_info::__interfaces::*, workspace::__interfaces::*};
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::workspace::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!(
            "./protocols/cosmic-toplevel-management-unstable-v1.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "./protocols/cosmic-toplevel-management-unstable-v1.xml"
    );
}

pub(super) mod overlap_notify {
    use crate::overlay::wayland::layer_shell::*;
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::ext::foreign_toplevel_list::v1::client::*;

    pub mod __interfaces {
        use crate::overlay::wayland::layer_shell::__interfaces::*;
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::foreign_toplevel_list::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("./protocols/cosmic-overlap-notify-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("./protocols/cosmic-overlap-notify-unstable-v1.xml");
}
