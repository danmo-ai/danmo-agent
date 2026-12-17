pub mod danmo {
    pub mod agent {
        pub mod v1 {
            tonic::include_proto!("danmo.agent.v1");
        }
    }
}

pub use danmo::agent::v1::*;
