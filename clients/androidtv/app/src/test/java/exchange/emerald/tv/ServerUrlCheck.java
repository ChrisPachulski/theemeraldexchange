package exchange.emerald.tv;

/**
 * Checks for {@link ServerUrl} that need neither JUnit nor the Android SDK:
 * clients/androidtv/check-java.sh compiles and runs this with the JDK alone.
 */
public final class ServerUrlCheck {
    private static int failures = 0;

    private static void eq(String input, String expected) {
        String actual = ServerUrl.normalize(input);
        boolean same = expected == null ? actual == null : expected.equals(actual);
        if (!same) {
            failures++;
            System.err.println("FAIL normalize(" + input + ") = " + actual + ", expected " + expected);
        }
    }

    public static void main(String[] args) {
        eq("https://emerald.example", "https://emerald.example");
        eq("  https://Emerald.Example/  ", "https://emerald.example");
        eq("emerald.example", "https://emerald.example");
        eq("emerald.example:8443/base/", "https://emerald.example:8443/base");
        eq("https://emerald.example:443", "https://emerald.example");
        // Mixed content could never load from the https app origin.
        eq("http://emerald.example", null);
        eq("ftp://emerald.example", null);
        eq("https://user:pw@emerald.example", null);
        eq("https://emerald.example/?x=1", null);
        eq("https://emerald.example/#frag", null);
        eq("https://", null);
        eq("not a url", null);
        eq("", null);
        eq(null, null);
        if (!"https://emerald.example:8443".equals(ServerUrl.origin("https://emerald.example:8443/base"))) {
            failures++;
            System.err.println("FAIL origin() with a path");
        }
        if (!"https://emerald.example".equals(ServerUrl.origin("https://emerald.example"))) {
            failures++;
            System.err.println("FAIL origin() without a path");
        }
        if (failures > 0) {
            System.err.println(failures + " ServerUrl check(s) failed");
            System.exit(1);
        }
        System.out.println("ServerUrl: 16 checks passed");
    }
}
