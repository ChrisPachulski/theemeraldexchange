' Channel entry point. Launch deep-link params go to the scene as launchArgs;
' deep links that arrive while the channel is running (roInput, enabled by
' supports_input_launch=1 in the manifest) go to inputArgs.
sub Main(args as dynamic)
    screen = CreateObject("roSGScreen")
    port = CreateObject("roMessagePort")
    screen.SetMessagePort(port)
    input = CreateObject("roInput")
    input.SetMessagePort(port)
    scene = screen.CreateScene("MainScene")
    screen.Show()
    scene.observeField("exitChannel", port)
    if type(args) = "roAssociativeArray" then scene.launchArgs = args else scene.launchArgs = {}
    while true
        msg = wait(0, port)
        kind = type(msg)
        if kind = "roSGScreenEvent"
            if msg.isScreenClosed() then return
        else if kind = "roInputEvent"
            if msg.isInput() then scene.inputArgs = msg.GetInfo()
        else if kind = "roSGNodeEvent"
            if msg.getField() = "exitChannel" then return
        end if
    end while
end sub
