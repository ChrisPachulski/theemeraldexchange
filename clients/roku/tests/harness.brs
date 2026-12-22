' Minimal assertion harness for the off-device interpreter (@rokucommunity/brs).
sub T_Init()
    g = GetGlobalAA()
    g.passed = 0
    g.failed = 0
end sub

sub T_Eq(name as string, actual as dynamic, expected as dynamic)
    g = GetGlobalAA()
    a = T_Repr(actual)
    e = T_Repr(expected)
    if a = e
        g.passed = g.passed + 1
        print "ok - " + name
    else
        g.failed = g.failed + 1
        print "not ok - " + name
        print "    expected: " + e
        print "    actual:   " + a
    end if
end sub

sub T_True(name as string, value as dynamic)
    T_Eq(name, value, true)
end sub

function T_Repr(v as dynamic) as string
    if v = invalid then return "invalid"
    t = type(v)
    if t = "roAssociativeArray" or t = "roArray" then return FormatJson(v)
    if t = "String" or t = "roString" then return chr(34) + v + chr(34)
    return EE_Str(v)
end function

function T_Fixture(name as string) as dynamic
    return ParseJson(ReadAsciiFile("pkg:/contract/fixtures/" + name + ".json"))
end function

sub T_Done()
    g = GetGlobalAA()
    print "TESTS passed=" + g.passed.ToStr() + " failed=" + g.failed.ToStr()
end sub
