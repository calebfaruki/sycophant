use include_dir::{include_dir, Dir};

const _: &str = include_str!(concat!(env!("OUT_DIR"), "/charts.stamp"));

pub(crate) static CLUSTER_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-cluster");
pub(crate) static TENANT_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-tenant");
pub(crate) static AGENT_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-agent");
pub(crate) static INFERENCE_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-inference");
pub(crate) static TOOLSET_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-toolset");
pub(crate) static USER_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-user");
pub(crate) static CHANNEL_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-channel");
pub(crate) static COMMANDS_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-commands");

pub(crate) static DEX_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-dex");
pub(crate) static GVISOR_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-gvisor");
pub(crate) static KYVERNO_CRDS_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/kyverno-crds");
pub(crate) static OBJECTSTORE_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-objectstore");
pub(crate) static INGRESS_CHART: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../charts/sycophant-ingress");

pub(crate) fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
