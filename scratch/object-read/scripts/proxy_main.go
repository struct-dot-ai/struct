// Counting reverse proxy for Azure Blob (Azurite or real). Counts requests by class and bytes.
// Env: LISTEN (default 127.0.0.1:10001), UPSTREAM (default http://127.0.0.1:10000), LOG (optional file).
// Control: GET /__counters returns JSON; POST /__reset zeroes counters. Never logs query strings other than comp/restype.
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"sync"
	"time"
)

type counters struct {
	Get, List, Head, Put, Other int64
	BytesOut, BytesIn            int64
	Status                       map[string]int64
}

var (
	mu  sync.Mutex
	c   = counters{Status: map[string]int64{}}
	lf  *os.File
	lmu sync.Mutex
)

type countBody struct {
	io.ReadCloser
	n *int64
}

func (b countBody) Read(p []byte) (int, error) {
	n, err := b.ReadCloser.Read(p)
	mu.Lock()
	*b.n += int64(n)
	mu.Unlock()
	return n, err
}

func class(r *http.Request) string {
	q := r.URL.Query()
	comp, restype := q.Get("comp"), q.Get("restype")
	switch {
	case r.Method == "HEAD":
		return "HEAD"
	case r.Method == "GET" && comp == "list":
		return "LIST"
	case r.Method == "GET" && comp == "" && restype == "":
		return "GET"
	case r.Method == "PUT":
		return "PUT"
	}
	return "OTHER"
}

func main() {
	listen := getenv("LISTEN", "127.0.0.1:10001")
	up, _ := url.Parse(getenv("UPSTREAM", "http://127.0.0.1:10000"))
	if p := os.Getenv("LOG"); p != "" {
		lf, _ = os.OpenFile(p, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0644)
	}
	rp := httputil.NewSingleHostReverseProxy(up)
	orig := rp.Director
	rp.Director = func(r *http.Request) { orig(r); r.Host = up.Host }
	rp.ModifyResponse = func(resp *http.Response) error {
		r := resp.Request
		cl := class(r)
		mu.Lock()
		switch cl {
		case "GET":
			c.Get++
		case "LIST":
			c.List++
		case "HEAD":
			c.Head++
		case "PUT":
			c.Put++
		default:
			c.Other++
		}
		c.Status[fmt.Sprint(resp.StatusCode)]++
		mu.Unlock()
		if resp.Body != nil {
			resp.Body = countBody{resp.Body, &c.BytesOut}
		}
		if lf != nil {
			q := r.URL.Query()
			lmu.Lock()
			fmt.Fprintf(lf, "%d\t%s\t%s\t%s\tcomp=%s\trestype=%s\t%d\t%d\t%s\n", time.Now().UnixMilli(), cl, r.Method, r.URL.Path, q.Get("comp"), q.Get("restype"), resp.StatusCode, resp.ContentLength, r.Header.Get("x-ms-range")+r.Header.Get("Range"))
			lmu.Unlock()
		}
		return nil
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/__counters", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		json.NewEncoder(w).Encode(c)
	})
	mux.HandleFunc("/__reset", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		c = counters{Status: map[string]int64{}}
		mu.Unlock()
		w.Write([]byte("ok"))
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if r.Body != nil {
			r.Body = countBody{r.Body, &c.BytesIn}
		}
		rp.ServeHTTP(w, r)
	})
	srv := &http.Server{Addr: listen, Handler: mux}
	fmt.Println("proxy", listen, "->", up.Host)
	panic(srv.ListenAndServe())
}

func getenv(k, d string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return d
}
