// standin: every process the outage-replay rig runs, in one static binary.
//
// The faults under test are about topology (who resolves whom, who shares
// whose network namespace, what restarts what), so the services are stand-ins
// that keep exactly the behaviour those faults touch:
//
//	gateway   resolves its sibling services by name on every request, as
//	          eex-gateway does through the *_URL variables of docker-compose.yml
//	sibling   answers /health and /whoami (iptv, media-core, transcoder, recommender)
//	tunnel    cloudflared: dials OUT to the edge from its own network namespace
//	          and forwards each request to its origin (TCP or unix socket)
//	edge      Cloudflare's edge: the only way in for the external probe
//	measure   the external probe: seconds from a fault to a stable recovery
//	vpn       a VPN container that creates tun0 some seconds after it starts
//	vpnchild  a container that latches "firewalled" when tun0 is missing at start
//	curl      `curl -fsS [--unix-socket P] URL`, so compose healthchecks run verbatim
//	ffmpeg    answers -version, for the real gateway's boot check
//	loup      brings the loopback interface up in the rig's network namespace
//	dns       the host's upstream resolver, for names outside the stack
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"
	"unsafe"
)

func env(k, d string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return d
}

func main() {
	role := filepath.Base(os.Args[0])
	args := os.Args[1:]
	if role == "standin" || role == "main" {
		if len(args) == 0 {
			role = env("STANDIN_ROLE", "")
		} else {
			role, args = args[0], args[1:]
		}
	}
	switch role {
	case "gateway", "eex-gateway":
		gateway()
	case "loup":
		loopbackUp()
	case "dns":
		dnsServer(args)
	case "rm-socket":
		p := os.Getenv("TUNNEL_SOCKET_PATH")
		if p == "" || os.Remove(p) != nil {
			os.Exit(1)
		}
	case "sibling":
		sibling()
	case "tunnel":
		tunnel()
	case "edge":
		edge(args)
	case "measure":
		measure(args)
	case "vpn":
		vpn()
	case "vpnchild":
		vpnchild()
	case "curl":
		os.Exit(curl(args))
	case "ffmpeg", "ffprobe":
		fmt.Println("ffmpeg version 6.1.1-standin Copyright (c) the outage-replay rig")
	default:
		fmt.Fprintln(os.Stderr, "standin: unknown role", role)
		os.Exit(2)
	}
}

// A client that opens a new connection, and so resolves the name again, for
// every request: a kept-alive connection would hide a dead resolver.
func freshClient(timeout time.Duration) *http.Client {
	return &http.Client{Timeout: timeout, Transport: &http.Transport{DisableKeepAlives: true}}
}

func waitForSignal() {
	c := make(chan os.Signal, 1)
	signal.Notify(c, syscall.SIGTERM, syscall.SIGINT)
	<-c
}

// ---------------------------------------------------------------- sibling

func sibling() {
	name := env("STANDIN_NAME", "sibling")
	// Any path: the real gateway forwards /api/iptv/... as it came.
	h := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { fmt.Fprintf(w, "{\"service\":%q}\n", name) })
	srv := &http.Server{Addr: ":" + env("STANDIN_PORT", "8000"), Handler: h}
	// One connection per request: a caller's kept-alive connection would go
	// on working without any name lookup and hide a dead resolver.
	srv.SetKeepAlivesEnabled(false)
	go func() { waitForSignal(); os.Exit(0) }()
	panic(srv.ListenAndServe())
}

// ---------------------------------------------------------------- gateway

var siblingEnv = map[string]string{
	"iptv":        "IPTV_SERVICE_URL",
	"media-core":  "MEDIA_CORE_URL",
	"transcoder":  "MEDIA_TRANSCODER_URL",
	"recommender": "RECOMMENDER_URL",
}

type ctxKey int

const viaUnix ctxKey = 0

func gateway() {
	client := freshClient(2 * time.Second)
	sock := os.Getenv("TUNNEL_SOCKET_PATH")
	trust := os.Getenv("TRUST_CLIENT_IP_HEADERS") == "1"
	one := func(name string) error {
		base := os.Getenv(siblingEnv[name])
		if base == "" {
			return fmt.Errorf("%s: no URL configured", name)
		}
		resp, err := client.Get(strings.TrimRight(base, "/") + "/whoami")
		if err != nil {
			return fmt.Errorf("%s: %v", name, err)
		}
		defer resp.Body.Close()
		if resp.StatusCode != 200 {
			return fmt.Errorf("%s: status %d", name, resp.StatusCode)
		}
		return nil
	}
	mux := http.NewServeMux()
	// As in the incident: health needs no sibling, so it stays 200.
	mux.HandleFunc("/api/health", func(w http.ResponseWriter, _ *http.Request) {
		io.WriteString(w, "{\"ok\":true}\n")
	})
	mux.HandleFunc("/api/all", func(w http.ResponseWriter, _ *http.Request) {
		var failed []string
		for name := range siblingEnv {
			if err := one(name); err != nil {
				failed = append(failed, err.Error())
			}
		}
		// And one name outside the stack, as a provider or TMDB lookup is.
		if ext := os.Getenv("RIG_EXTERNAL_URL"); ext != "" {
			if resp, err := client.Get(ext); err != nil {
				failed = append(failed, "external: "+err.Error())
			} else {
				resp.Body.Close()
				if resp.StatusCode != 200 {
					failed = append(failed, fmt.Sprintf("external: status %d", resp.StatusCode))
				}
			}
		}
		if len(failed) > 0 {
			w.WriteHeader(http.StatusGatewayTimeout)
			fmt.Fprintf(w, "{\"error\":\"upstream\",\"failed\":%q}\n", failed)
			return
		}
		io.WriteString(w, "{\"siblings\":\"all-ok\"}\n")
	})
	// The address the gateway would key a rate-limit bucket on. With a tunnel
	// socket configured it is believed only on that socket.
	mux.HandleFunc("/api/client", func(w http.ResponseWriter, r *http.Request) {
		addr := ""
		if trust && (sock == "" || r.Context().Value(viaUnix) != nil) {
			addr = r.Header.Get("CF-Connecting-IP")
		}
		fmt.Fprintf(w, "{\"client\":%q}\n", addr)
	})
	if sock != "" {
		os.Remove(sock)
		l, err := net.Listen("unix", sock)
		if err != nil {
			fmt.Fprintln(os.Stderr, "gateway: tunnel socket:", err)
			os.Exit(1)
		}
		os.Chmod(sock, 0o666)
		srv := &http.Server{Handler: mux, ConnContext: func(ctx context.Context, _ net.Conn) context.Context {
			return context.WithValue(ctx, viaUnix, true)
		}}
		go func() { panic(srv.Serve(l)) }()
	}
	go func() { waitForSignal(); os.Exit(0) }()
	panic(http.ListenAndServe(":"+env("PORT", "3001"), mux))
}

// ---------------------------------------------------------------- tunnel / edge

type job struct {
	ID     string `json:"id"`
	Path   string `json:"path"`
	Client string `json:"client"`
	Cookie string `json:"cookie,omitempty"`
}

type result struct {
	Status int    `json:"status"`
	Body   string `json:"body"`
}

// originClient reaches the origin the way cloudflared's ingress rule says:
// http://host:port, or unix:/path for a unix socket.
func originClient(origin string) (*http.Client, string) {
	if path, ok := strings.CutPrefix(origin, "unix:"); ok {
		tr := &http.Transport{DisableKeepAlives: true, DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			var d net.Dialer
			return d.DialContext(ctx, "unix", path)
		}}
		return &http.Client{Timeout: 3 * time.Second, Transport: tr}, "http://origin"
	}
	return freshClient(3 * time.Second), strings.TrimRight(origin, "/")
}

func tunnel() {
	edgeURL := strings.TrimRight(env("EDGE_URL", ""), "/")
	origin := env("TUNNEL_ORIGIN", "http://localhost:3001")
	oc, base := originClient(origin)
	ec := freshClient(8 * time.Second)
	fmt.Printf("tunnel: edge=%s origin=%s\n", edgeURL, origin)
	go func() { waitForSignal(); os.Exit(0) }()
	for {
		resp, err := ec.Get(edgeURL + "/pull")
		if err != nil {
			// A dead network namespace lands here ("network is unreachable")
			// and stays here: the process keeps running, as cloudflared did.
			fmt.Println("tunnel: failed to dial edge:", err)
			time.Sleep(500 * time.Millisecond)
			continue
		}
		var j job
		status := resp.StatusCode
		json.NewDecoder(resp.Body).Decode(&j)
		resp.Body.Close()
		if status != 200 || j.ID == "" {
			continue
		}
		res := result{Status: 502, Body: "origin unreachable"}
		req, _ := http.NewRequest("GET", base+j.Path, nil)
		// What Cloudflare's edge does: it overwrites the header with the
		// address it saw, whatever the client sent.
		req.Header.Set("CF-Connecting-IP", j.Client)
		if j.Cookie != "" {
			req.Header.Set("Cookie", j.Cookie)
		}
		if r, err := oc.Do(req); err == nil {
			b, _ := io.ReadAll(io.LimitReader(r.Body, 1<<16))
			r.Body.Close()
			res = result{Status: r.StatusCode, Body: string(b)}
		} else {
			res.Body = "origin unreachable: " + err.Error()
		}
		b, _ := json.Marshal(res)
		if r, err := ec.Post(edgeURL+"/push?id="+j.ID, "application/json", bytes.NewReader(b)); err == nil {
			r.Body.Close()
		}
	}
}

func edge(args []string) {
	fs := flag.NewFlagSet("edge", flag.ExitOnError)
	listen := fs.String("listen", "0.0.0.0:18080", "address")
	fs.Parse(args)
	var mu sync.Mutex
	waiting := map[string]chan result{}
	jobs := make(chan job, 64)
	n := 0
	mux := http.NewServeMux()
	mux.HandleFunc("/pull", func(w http.ResponseWriter, r *http.Request) {
		deadline := time.After(4 * time.Second)
		for {
			select {
			case j := <-jobs:
				mu.Lock()
				_, live := waiting[j.ID]
				mu.Unlock()
				if !live {
					continue // the probe gave up on it already
				}
				json.NewEncoder(w).Encode(j)
				return
			case <-deadline:
				w.WriteHeader(204)
				return
			case <-r.Context().Done():
				return
			}
		}
	})
	mux.HandleFunc("/push", func(w http.ResponseWriter, r *http.Request) {
		var res result
		json.NewDecoder(r.Body).Decode(&res)
		mu.Lock()
		ch := waiting[r.URL.Query().Get("id")]
		mu.Unlock()
		if ch != nil {
			select {
			case ch <- res:
			default:
			}
		}
	})
	// The outside service the gateway calls by name (see dnsServer).
	mux.HandleFunc("/upstream", func(w http.ResponseWriter, _ *http.Request) { io.WriteString(w, "upstream-ok\n") })
	// The public side. No tunnel answering in time is Cloudflare's 530.
	mux.HandleFunc("/probe", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		n++
		id := fmt.Sprintf("j%d", n)
		ch := make(chan result, 1)
		waiting[id] = ch
		mu.Unlock()
		defer func() { mu.Lock(); delete(waiting, id); mu.Unlock() }()
		host, _, _ := net.SplitHostPort(r.RemoteAddr)
		j := job{ID: id, Path: r.URL.Query().Get("path"), Client: host, Cookie: r.Header.Get("Cookie")}
		select {
		case jobs <- j:
		default:
		}
		select {
		case res := <-ch:
			w.WriteHeader(res.Status)
			io.WriteString(w, res.Body)
		case <-time.After(2500 * time.Millisecond):
			w.WriteHeader(530)
			io.WriteString(w, "error code: 1033 (no tunnel)\n")
		}
	})
	panic(http.ListenAndServe(*listen, mux))
}

// ---------------------------------------------------------------- measure

// measure samples the public path, starting -lead seconds BEFORE the fault is
// injected, so the outage itself is seen. Times are seconds since the fault.
// "Recovered" is the start of the first run of good answers that lasts
// -stable seconds; the run must still be going -min seconds after the fault,
// so a fault that takes a while to bite is not scored as a pass.
func measure(args []string) {
	fs := flag.NewFlagSet("measure", flag.ExitOnError)
	target := fs.String("url", "", "probe URL")
	urlFile := fs.String("urlfile", "", "read the probe URL from this file before every sample")
	want := fs.String("want", "", "substring a correct answer contains")
	lead := fs.Float64("lead", 0, "seconds sampled before the fault")
	timeout := fs.Float64("timeout", 90, "seconds after the fault before giving up")
	stable := fs.Float64("stable", 8, "seconds of unbroken good answers that count as recovered")
	minWatch := fs.Float64("min", 20, "seconds to keep watching even when nothing fails")
	cookie := fs.String("cookie", "", "Cookie header")
	fs.Parse(args)
	c := freshClient(4 * time.Second)
	start := time.Now()
	since := func() float64 { return time.Since(start).Seconds() - *lead }
	var fails, samples, before int
	firstFail, lastFail, goodSince := -1.0, -1.0, -1.0
	last := ""
	for since() < *timeout {
		t := since()
		good := false
		if *urlFile != "" {
			b, _ := os.ReadFile(*urlFile)
			*target = strings.TrimSpace(string(b))
		}
		req, err := http.NewRequest("GET", *target, nil)
		if err != nil {
			req, _ = http.NewRequest("GET", "http://127.0.0.1:9/no-address-yet", nil)
		}
		if *cookie != "" {
			req.Header.Set("Cookie", *cookie)
		}
		if resp, err := c.Do(req); err != nil {
			last = "error: " + err.Error()
		} else {
			b, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
			resp.Body.Close()
			good = resp.StatusCode == 200 && strings.Contains(string(b), *want)
			last = fmt.Sprintf("%d %s", resp.StatusCode, strings.TrimSpace(string(b)))
		}
		switch {
		case t < 0 && !good:
			before++ // broken before the fault: the scenario was not set up
		case t < 0:
		case good:
			samples++
			if goodSince < 0 {
				goodSince = t
			}
		default:
			samples++
			fails++
			if firstFail < 0 {
				firstFail = t
			}
			lastFail = since()
			goodSince = -1
		}
		if goodSince >= 0 && since()-goodSince >= *stable && since() >= *minWatch {
			break
		}
		time.Sleep(250 * time.Millisecond)
	}
	out := map[string]any{"samples": samples, "fails": fails, "outage_observed": fails > 0, "last": last,
		"watched_s": round1(since()), "bad_before_fault": before}
	if goodSince >= 0 && since()-goodSince >= *stable {
		out["recovered"] = true
		if fails == 0 {
			out["recovery_s"] = 0.0
		} else {
			out["recovery_s"] = round1(goodSince)
			out["first_fail_s"] = round1(firstFail)
			out["last_fail_s"] = round1(lastFail)
		}
	} else {
		out["recovered"] = false
		if firstFail >= 0 {
			out["first_fail_s"] = round1(firstFail)
		}
	}
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
}

func round1(f float64) float64 { return float64(int(f*10+0.5)) / 10 }

// ---------------------------------------------------------------- vpn pair

func hasIface(name string) bool {
	b, _ := os.ReadFile("/proc/net/dev")
	for _, line := range strings.Split(string(b), "\n") {
		if strings.HasPrefix(strings.TrimSpace(line), name+":") {
			return true
		}
	}
	return false
}

// vpn: like gluetun, the tunnel interface appears only once the VPN is up.
func vpn() {
	delay, _ := time.ParseDuration(env("VPN_UP_DELAY", "8s"))
	go func() {
		time.Sleep(delay)
		fd, err := syscall.Open("/dev/net/tun", syscall.O_RDWR, 0)
		if err != nil {
			fmt.Fprintln(os.Stderr, "vpn: /dev/net/tun:", err)
			os.Exit(1)
		}
		var ifr [40]byte
		copy(ifr[:], "tun0")
		*(*uint16)(unsafe.Pointer(&ifr[16])) = 0x0001 | 0x1000 // IFF_TUN | IFF_NO_PI
		if _, _, e := syscall.Syscall(syscall.SYS_IOCTL, uintptr(fd), 0x400454ca, uintptr(unsafe.Pointer(&ifr[0]))); e != 0 {
			fmt.Fprintln(os.Stderr, "vpn: TUNSETIFF:", e)
			os.Exit(1)
		}
		fmt.Println("vpn: tun0 is up")
	}()
	mux := http.NewServeMux()
	mux.HandleFunc("/health", func(w http.ResponseWriter, _ *http.Request) {
		if !hasIface("tun0") {
			w.WriteHeader(503)
		}
	})
	go func() { waitForSignal(); os.Exit(0) }()
	panic(http.ListenAndServe("127.0.0.1:9999", mux))
}

// vpnchild: like qbittorrent, it picks its interface once, at start. Without
// tun0 it serves plain HTTP happily and stays "firewalled".
func vpnchild() {
	state := "firewalled"
	if hasIface("tun0") {
		state = "bound"
	}
	fmt.Println("vpnchild: started", state)
	mux := http.NewServeMux()
	mux.HandleFunc("/status", func(w http.ResponseWriter, _ *http.Request) {
		fmt.Fprintf(w, "{\"session\":%q}\n", state)
	})
	go func() { waitForSignal(); os.Exit(0) }()
	panic(http.ListenAndServe(":8080", mux))
}

// dnsServer is the host's upstream resolver: every A query is answered with
// one address (where the edge and its /upstream listen), everything else
// with an empty answer. It must listen ON the address it is asked at: a
// reply from another source address is dropped by the asker. Docker's embedded DNS forwards outside names to it;
// a container with the host's resolv.conf mounted asks it directly.
func dnsServer(args []string) {
	fs := flag.NewFlagSet("dns", flag.ExitOnError)
	listen := fs.String("listen", "0.0.0.0:53", "UDP address")
	answer := fs.String("answer", "172.17.0.1", "the A record for every name")
	fs.Parse(args)
	ip := net.ParseIP(*answer).To4()
	pc, err := net.ListenPacket("udp", *listen)
	if err != nil {
		panic(err)
	}
	buf := make([]byte, 1500)
	for {
		n, addr, err := pc.ReadFrom(buf)
		if err != nil || n < 12 {
			continue
		}
		q := buf[:n]
		// The question: labels up to a zero byte, then type and class.
		end := 12
		for end < n && q[end] != 0 {
			end += int(q[end]) + 1
		}
		end += 5
		if end > n {
			continue
		}
		qtype := uint16(q[end-4])<<8 | uint16(q[end-3])
		resp := append([]byte{}, q[:end]...)
		resp[2], resp[3] = 0x84|q[2]&0x01, 0x80 // response, authoritative, RD copied, RA
		resp[6], resp[7], resp[8], resp[9], resp[10], resp[11] = 0, 0, 0, 0, 0, 0
		if qtype == 1 {
			resp[7] = 1
			resp = append(resp, 0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4)
			resp = append(resp, ip...)
		}
		pc.WriteTo(resp, addr)
	}
}

// loopbackUp brings lo up in a fresh network namespace (hosts without iproute2).
func loopbackUp() {
	fd, err := syscall.Socket(syscall.AF_INET, syscall.SOCK_DGRAM, 0)
	if err != nil {
		panic(err)
	}
	var ifr [40]byte
	copy(ifr[:], "lo")
	const siocgifflags, siocsifflags = 0x8913, 0x8914
	if _, _, e := syscall.Syscall(syscall.SYS_IOCTL, uintptr(fd), siocgifflags, uintptr(unsafe.Pointer(&ifr[0]))); e != 0 {
		panic(e)
	}
	*(*uint16)(unsafe.Pointer(&ifr[16])) |= syscall.IFF_UP
	if _, _, e := syscall.Syscall(syscall.SYS_IOCTL, uintptr(fd), siocsifflags, uintptr(unsafe.Pointer(&ifr[0]))); e != 0 {
		panic(e)
	}
}

// ---------------------------------------------------------------- curl

func curl(args []string) int {
	sock, target := "", ""
	for i := 0; i < len(args); i++ {
		switch {
		case args[i] == "--unix-socket" && i+1 < len(args):
			i++
			sock = args[i]
		case strings.HasPrefix(args[i], "-"):
		default:
			target = args[i]
		}
	}
	c := freshClient(3 * time.Second)
	if sock != "" {
		c, _ = originClient("unix:" + sock)
	}
	if _, err := url.Parse(target); err != nil || target == "" {
		return 3
	}
	resp, err := c.Get(target)
	if err != nil {
		fmt.Fprintln(os.Stderr, "curl:", err)
		return 7
	}
	defer resp.Body.Close()
	io.Copy(os.Stdout, resp.Body)
	if resp.StatusCode >= 400 {
		return 22
	}
	return 0
}
