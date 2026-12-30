// Command trove-away is Trove's own Tailscale. It joins the owner's private network without installing
// anything on the machine, and carries connections there and back. It never sees what is in them: TLS goes
// from one Trove to the other (docs/away.md).
//
// The Trove program that starts it writes one line of JSON to its standard input, the Start below, and
// reads lines of JSON from its standard output, each a State. More lines on the input are commands. When
// the input ends, so does this program, so it never outlives the one that started it.
package main

import (
	"bufio"
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"strings"
	"sync"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/envknob"
	"tailscale.com/ipn"
	"tailscale.com/tsnet"
)

// Start says what to do.
type Start struct {
	// Dir keeps the identity of this machine in the private network.
	Dir string `json:"dir"`
	// Hostname is what the machine is called there.
	Hostname string `json:"hostname"`
	// Control is another coordination server than Tailscale's own.
	Control string `json:"control"`
	// Secret opens every connection between the two programs, so that nobody else on this machine can.
	Secret string `json:"secret"`
	// Forward is where a Trove server takes connections that arrive on Ports. Without it, this is a
	// computer that only makes connections.
	Forward string `json:"forward"`
	Ports   []int  `json:"ports"`
}

// State is how it goes.
type State struct {
	// State is starting, sign_in, approve or on.
	State string `json:"state"`
	// URL is where somebody has to sign in. It is also there after a request to sign in again.
	URL string `json:"url,omitempty"`
	// IP is the address in the private network, and Name the name.
	IP   string `json:"ip,omitempty"`
	Name string `json:"name,omitempty"`
	// Account is who the machine belongs to.
	Account string `json:"account,omitempty"`
	// Expires is when somebody has to sign in again, in ms since 1970. Without it, never.
	Expires int64 `json:"expires,omitempty"`
	// Port is where connections to the private network can be asked for on this machine.
	Port int `json:"port,omitempty"`
	// Trouble is what Tailscale itself complains about.
	Trouble string `json:"trouble,omitempty"`
}

func main() {
	if len(os.Args) > 1 {
		fmt.Println("trove-away is a part of Trove, which starts it when it is needed.")
		return
	}
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "error:", err)
		os.Exit(1)
	}
}

func run() error {
	in := bufio.NewReader(os.Stdin)
	line, err := in.ReadBytes('\n')
	if err != nil {
		return err
	}
	var s Start
	if err := json.Unmarshal(line, &s); err != nil {
		return err
	}
	if s.Dir == "" || s.Secret == "" {
		return errors.New("dir and secret are needed")
	}
	// Nothing about anybody's use of Trove goes to Tailscale's log collection.
	envknob.SetNoLogsNoSupport()
	srv := &tsnet.Server{Dir: s.Dir, Hostname: s.Hostname, ControlURL: s.Control, UserLogf: func(string, ...any) {}}
	if os.Getenv("TROVE_AWAY_LOG") != "" {
		srv.Logf = func(f string, a ...any) { fmt.Fprintf(os.Stderr, f+"\n", a...) }
	}
	if err := srv.Start(); err != nil {
		return err
	}
	defer srv.Close()
	lc, err := srv.LocalClient()
	if err != nil {
		return err
	}
	port := 0
	if s.Forward != "" {
		for _, p := range s.Ports {
			l, err := srv.Listen("tcp", fmt.Sprintf(":%d", p))
			if err != nil {
				return err
			}
			go each(l, func(c net.Conn) { forward(c, s.Forward, s.Secret) })
		}
	} else {
		l, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			return err
		}
		port = l.Addr().(*net.TCPAddr).Port
		go each(l, func(c net.Conn) { dial(c, srv, s.Secret) })
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	// Nobody in the private network has any business with a computer that only makes connections.
	_, err = lc.EditPrefs(ctx, &ipn.MaskedPrefs{Prefs: ipn.Prefs{ShieldsUp: s.Forward == ""}, ShieldsUpSet: true})
	if err != nil {
		return err
	}
	go watch(ctx, lc, port)
	for {
		line, err := in.ReadString('\n')
		if err != nil {
			return nil
		}
		switch strings.TrimSpace(line) {
		case "login":
			if err := lc.StartLoginInteractive(ctx); err != nil {
				fmt.Fprintln(os.Stderr, "error:", err)
			}
		case "logout":
			// Without the internet, the machine stays in Tailscale's list until its owner removes it.
			ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			return lc.Logout(ctx)
		}
	}
}

// watch prints the state whenever it changes.
func watch(ctx context.Context, lc *local.Client, port int) {
	var last string
	var asked time.Time
	for ctx.Err() == nil {
		s := State{State: "starting", Port: port}
		wait := time.Second
		st, err := lc.Status(ctx)
		if err == nil {
			s.URL = st.AuthURL
			switch st.BackendState {
			case "Running":
				s.State, wait = "on", 3*time.Second
			case "NeedsLogin":
				if s.URL != "" {
					s.State = "sign_in"
				} else if time.Since(asked) > 10*time.Second {
					// After the first time, somebody has to ask for the address: the key has run out, or
					// the machine was removed.
					asked = time.Now()
					if err := lc.StartLoginInteractive(ctx); err != nil {
						s.Trouble = err.Error()
					}
				}
			case "NeedsMachineAuth":
				s.State = "approve"
			}
			if s.State == "on" && st.Self != nil {
				for _, ip := range st.TailscaleIPs {
					if ip.Is4() || s.IP == "" {
						s.IP = ip.String()
					}
				}
				s.Name = strings.TrimSuffix(st.Self.DNSName, ".")
				s.Account = st.User[st.Self.UserID].LoginName
				if st.Self.KeyExpiry != nil {
					s.Expires = st.Self.KeyExpiry.UnixMilli()
				}
			}
			if s.State == "starting" && s.Trouble == "" {
				s.Trouble = strings.Join(st.Health, " ")
			}
		} else {
			s.Trouble = err.Error()
		}
		b, _ := json.Marshal(s)
		if string(b) != last {
			last = string(b)
			fmt.Println(last)
		}
		select {
		case <-ctx.Done():
		case <-time.After(wait):
		}
	}
}

func each(l net.Listener, f func(net.Conn)) {
	for {
		c, err := l.Accept()
		if errors.Is(err, net.ErrClosed) {
			return
		}
		if err != nil {
			time.Sleep(200 * time.Millisecond)
			continue
		}
		go f(c)
	}
}

// forward hands a connection from the private network to the Trove server, and says where it is from.
func forward(c net.Conn, to, secret string) {
	defer c.Close()
	from, err := netip.ParseAddrPort(c.RemoteAddr().String())
	if err != nil {
		return
	}
	s, err := net.DialTimeout("tcp", to, 10*time.Second)
	if err != nil {
		return
	}
	defer s.Close()
	if _, err := fmt.Fprintf(s, "%s %s\n", secret, from.Addr()); err != nil {
		return
	}
	join(c, s)
}

// dial makes the connection to the private network that a program on this computer asks for with a line of
// the secret and the address. The answer is a line too: "ok", or why not.
func dial(c net.Conn, srv *tsnet.Server, secret string) {
	defer c.Close()
	c.SetDeadline(time.Now().Add(5 * time.Second))
	got, to, _ := strings.Cut(readLine(c), " ")
	if subtle.ConstantTimeCompare([]byte(got), []byte(secret)) != 1 {
		return
	}
	c.SetDeadline(time.Time{})
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	s, err := srv.Dial(ctx, "tcp", to)
	if err != nil {
		fmt.Fprintln(c, strings.ReplaceAll(err.Error(), "\n", " "))
		return
	}
	defer s.Close()
	if _, err := fmt.Fprintln(c, "ok"); err != nil {
		return
	}
	join(c, s)
}

// readLine takes no more than the line, because what follows is not for this program.
func readLine(r io.Reader) string {
	var out []byte
	b := make([]byte, 1)
	for len(out) < 300 {
		if _, err := io.ReadFull(r, b); err != nil {
			return ""
		}
		if b[0] == '\n' {
			return string(out)
		}
		out = append(out, b[0])
	}
	return ""
}

// join carries bytes both ways until both sides are done.
func join(a, b net.Conn) {
	var wg sync.WaitGroup
	one := func(to, from net.Conn) {
		_, err := io.CopyBuffer(to, from, make([]byte, 64<<10))
		if w, ok := to.(interface{ CloseWrite() error }); ok && err == nil {
			w.CloseWrite()
			return
		}
		a.Close()
		b.Close()
	}
	wg.Go(func() { one(a, b) })
	one(b, a)
	wg.Wait()
}
