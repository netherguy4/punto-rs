function report(window) {
    callDBus(
        "io.github.netherguy4.PuntoRs",
        "/Agent",
        "io.github.netherguy4.PuntoRs.Agent",
        "WindowActivated",
        window ? String(window.resourceClass) : ""
    );
}

workspace.windowActivated.connect(report);
report(workspace.activeWindow);
