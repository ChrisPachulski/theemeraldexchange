' Persistent settings (roRegistry, per-device, per-channel). The server URL and
' the device bearer live here and nowhere in the package.
function EE_RegRead(key as string) as string
    sec = CreateObject("roRegistrySection", "emerald")
    if sec.Exists(key) then return sec.Read(key)
    return ""
end function

sub EE_RegWrite(key as string, value as string)
    sec = CreateObject("roRegistrySection", "emerald")
    if value = ""
        sec.Delete(key)
    else
        sec.Write(key, value)
    end if
    sec.Flush()
end sub

' A stable id for this install: the channel-scoped client id Roku provides
' (resets with a factory reset), never a hardware serial.
function EE_DeviceId() as string
    id = EE_RegRead("deviceId")
    if id = ""
        id = "roku-" + CreateObject("roDeviceInfo").GetChannelClientId()
        EE_RegWrite("deviceId", id)
    end if
    return id
end function

function EE_DeviceName() as string
    info = CreateObject("roDeviceInfo")
    name = info.GetFriendlyName()
    if name = invalid or name = "" then name = info.GetModelDisplayName()
    if name = invalid or name = "" then name = "Roku"
    return Left(name, 60)
end function

' What this device can decode, for EE_BuildCaps.
function EE_DeviceFacts() as object
    info = CreateObject("roDeviceInfo")
    hevc = info.CanDecodeVideo({ Codec: "hevc" }).Result = true
    ac3 = info.CanDecodeAudio({ Codec: "ac3" }).Result = true
    eac3 = info.CanDecodeAudio({ Codec: "eac3" }).Result = true
    mode = info.GetVideoMode()
    uhd = Left(mode, 4) = "2160"
    return { hevc: hevc, ac3: ac3, eac3: eac3, uhd: uhd, altAudio: EE_RegRead("altAudio") <> "off" }
end function
