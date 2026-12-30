// Command testnet stands in for Tailscale's service in the tests: it lets machines in, tells them about
// each other and relays between them, all on this computer. It prints its address, which can also be
// given to it. A sign-in is confirmed with a request to /confirm?url=<the address the machine was given>.
package main

import (
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"testing"

	"tailscale.com/tstest/integration"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/logger"
)

// held is as much of a test as the relay needs.
type held struct{ testing.TB }

func (held) Helper()                   {}
func (held) Logf(string, ...any)       {}
func (held) Cleanup(func())            {}
func (held) Fatal(a ...any)            { fmt.Fprintln(os.Stderr, a...); os.Exit(1) }
func (held) Fatalf(f string, a ...any) { fmt.Fprintf(os.Stderr, f+"\n", a...); os.Exit(1) }

func main() {
	where := "127.0.0.1:0"
	if len(os.Args) > 1 {
		where = os.Args[1]
	}
	l, err := net.Listen("tcp", where)
	if err != nil {
		held{}.Fatal(err)
	}
	at := "http://" + l.Addr().String()
	control := &testcontrol.Server{
		DERPMap:         integration.RunDERPAndSTUN(held{}, logger.Discard, "127.0.0.1"),
		ExplicitBaseURL: at, RequireAuth: true, AllNodesSameUser: true, AllOnline: true, Logf: logger.Discard,
	}
	mux := http.NewServeMux()
	mux.Handle("/", control)
	mux.HandleFunc("/confirm", func(w http.ResponseWriter, r *http.Request) {
		if !control.CompleteAuth(r.FormValue("url")) {
			http.Error(w, "nobody asked for that", 404)
		}
	})
	mux.HandleFunc("/expire", func(w http.ResponseWriter, r *http.Request) {
		control.SetExpireAllNodes(r.FormValue("on") == "true")
	})
	go http.Serve(l, mux)
	fmt.Println(at)
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, os.Interrupt)
	<-stop
}
