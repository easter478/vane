fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("probe.ico");
        res.set("ProductName", "Vane Probe");
        res.set("FileDescription", "Vane Probe - Lian Li device check");
        let _ = res.compile();
    }
}
