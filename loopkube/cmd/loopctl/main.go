// loopctl is loopkube's command line: it reads and writes objects through
// the API server, from JSON manifests.
//
//	loopctl [--api URL] [--ca FILE] [--token-file FILE] COMMAND ...
//
//	loopctl apply  -f FILE|-               create each object, or update it to match
//	loopctl get    RESOURCE [NAME] [-n NS | -A] [-o json] [--reveal]
//	loopctl delete RESOURCE NAME [-n NS]
//	loopctl delete -f FILE|-
//
// --api, --ca and --token-file default to $LOOPKUBE_API, $LOOPKUBE_CA and
// $LOOPKUBE_TOKEN_FILE. The token is read from a file, never taken on the
// command line, where every user of the machine could read it in /proc.
//
// A manifest is one JSON object, several in a row, a JSON array of them or
// {"items": [...]}. Each needs kind and metadata.name; namespaced kinds go
// to metadata.namespace, else to -n, else to "default". Unknown fields at
// the top of an object (a misspelt "metdata") are an error, not ignored.
//
// Secret values never reach the terminal by accident: -o json shows their
// size only, unless --reveal.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"reflect"
	"sort"
	"strings"
	"text/tabwriter"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdin, os.Stdout, os.Stderr))
}

type cli struct {
	c      *client.Client
	stdin  io.Reader
	out    io.Writer
	errw   io.Writer
	failed bool
}

func (l *cli) fail(format string, a ...any) {
	fmt.Fprintf(l.errw, "loopctl: "+format+"\n", a...)
	l.failed = true
}

var usage = `usage: loopctl [--api URL] [--ca FILE] [--token-file FILE] COMMAND
  apply  -f FILE|-
  get    RESOURCE [NAME] [-n NS | -A] [-o json] [--reveal]
  delete RESOURCE NAME [-n NS]
  delete -f FILE|-
resources: ` + resourceNames

var resourceNames = func() string {
	var s []string
	for _, r := range api.Resources {
		s = append(s, r.Plural)
	}
	return strings.Join(s, ", ")
}()

func run(args []string, stdin io.Reader, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("loopctl", flag.ContinueOnError)
	fs.SetOutput(stderr)
	fs.Usage = func() { fmt.Fprintln(stderr, usage) }
	apiURL := fs.String("api", envOr("LOOPKUBE_API", client.DefaultAPI), "API server URL")
	caFile := fs.String("ca", os.Getenv("LOOPKUBE_CA"), "the cluster's CA certificate")
	tokenFile := fs.String("token-file", os.Getenv("LOOPKUBE_TOKEN_FILE"), "file holding the bearer token")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	if fs.NArg() == 0 {
		fs.Usage()
		return 2
	}
	cmd, rest := fs.Arg(0), fs.Args()[1:]
	switch cmd {
	case "apply", "get", "delete":
	default:
		fmt.Fprintf(stderr, "loopctl: unknown command %q\n%s\n", cmd, usage)
		return 2
	}
	c, err := client.Load(*apiURL, *tokenFile, *caFile)
	if err != nil {
		fmt.Fprintln(stderr, "loopctl:", err)
		return 2
	}
	l := &cli{c: c, stdin: stdin, out: stdout, errw: stderr}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	var code int
	switch cmd {
	case "apply":
		code = l.apply(ctx, rest)
	case "get":
		code = l.get(ctx, rest)
	case "delete":
		code = l.delete(ctx, rest)
	}
	if code == 0 && l.failed {
		code = 1
	}
	return code
}

func envOr(name, def string) string {
	if v := os.Getenv(name); v != "" {
		return v
	}
	return def
}

// parse lets flags come after positional arguments too, as in
// "get pods -n web".
func parse(fs *flag.FlagSet, args []string) ([]string, error) {
	var pos []string
	for {
		if err := fs.Parse(args); err != nil {
			return nil, err
		}
		if fs.NArg() == 0 {
			return pos, nil
		}
		pos = append(pos, fs.Arg(0))
		args = fs.Args()[1:]
	}
}

// lookup takes a plural, a kind in any case or a short name.
func lookup(name string) (api.Resource, error) {
	short := map[string]string{"po": "pods", "no": "nodes", "rs": "replicasets", "sts": "statefulsets", "svc": "services", "ep": "endpoints", "job": "jobs"}
	n := strings.ToLower(name)
	if p, ok := short[n]; ok {
		n = p
	}
	for _, r := range api.Resources {
		if n == r.Plural || n == strings.ToLower(r.Kind) {
			return r, nil
		}
	}
	return api.Resource{}, fmt.Errorf("unknown resource %q (one of: %s)", name, resourceNames)
}

func byKind(kind string) (api.Resource, bool) {
	for _, r := range api.Resources {
		if r.Kind == kind {
			return r, true
		}
	}
	return api.Resource{}, false
}

// readManifests reads every object of a file ("-" for stdin).
func (l *cli) readManifests(file string) ([]*api.Object, error) {
	var r io.Reader = l.stdin
	if file != "-" {
		f, err := os.Open(file)
		if err != nil {
			return nil, err
		}
		defer f.Close()
		r = f
	}
	raw, err := io.ReadAll(io.LimitReader(r, 16<<20))
	if err != nil {
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	var objs []*api.Object
	for n := 1; ; n++ {
		var doc json.RawMessage
		if err := dec.Decode(&doc); err == io.EOF {
			break
		} else if err != nil {
			return nil, fmt.Errorf("%s: document %d: %w", file, n, err)
		}
		more, err := unpack(doc)
		if err != nil {
			return nil, fmt.Errorf("%s: document %d: %w", file, n, err)
		}
		objs = append(objs, more...)
	}
	if len(objs) == 0 {
		return nil, fmt.Errorf("%s holds no objects", file)
	}
	return objs, nil
}

func unpack(doc json.RawMessage) ([]*api.Object, error) {
	doc = bytes.TrimSpace(doc)
	var items []json.RawMessage
	switch {
	case len(doc) > 0 && doc[0] == '[':
		if err := json.Unmarshal(doc, &items); err != nil {
			return nil, err
		}
	default:
		var probe struct {
			Kind  string            `json:"kind"`
			Items []json.RawMessage `json:"items"`
		}
		if err := json.Unmarshal(doc, &probe); err != nil {
			return nil, err
		}
		if probe.Items != nil && (probe.Kind == "" || probe.Kind == "List") {
			items = probe.Items
		} else {
			items = []json.RawMessage{doc}
		}
	}
	var objs []*api.Object
	for i, it := range items {
		dec := json.NewDecoder(bytes.NewReader(it))
		dec.DisallowUnknownFields()
		var o api.Object
		if err := dec.Decode(&o); err != nil {
			return nil, fmt.Errorf("object %d: %w", i+1, err)
		}
		if o.Kind == "" || o.Metadata.Name == "" {
			return nil, fmt.Errorf("object %d: kind and metadata.name are required", i+1)
		}
		objs = append(objs, &o)
	}
	return objs, nil
}

// place checks an object's kind and version and settles its namespace.
func place(o *api.Object, ns string) (api.Resource, error) {
	res, ok := byKind(o.Kind)
	if !ok {
		return res, fmt.Errorf("unknown kind %q", o.Kind)
	}
	if o.APIVersion == "" {
		o.APIVersion = api.APIVersion
	} else if o.APIVersion != api.APIVersion {
		return res, fmt.Errorf("apiVersion %q, want %q", o.APIVersion, api.APIVersion)
	}
	switch {
	case !res.Namespaced && o.Metadata.Namespace != "":
		return res, fmt.Errorf("%s are not namespaced", res.Plural)
	case !res.Namespaced:
	case o.Metadata.Namespace == "" && ns != "":
		o.Metadata.Namespace = ns
	case o.Metadata.Namespace == "":
		o.Metadata.Namespace = "default"
	case ns != "" && ns != o.Metadata.Namespace:
		return res, fmt.Errorf("namespace %q in the manifest, but -n %q", o.Metadata.Namespace, ns)
	}
	return res, nil
}

func ref(res api.Resource, o *api.Object) string {
	return strings.ToLower(res.Kind) + "/" + o.Metadata.Name
}

func (l *cli) apply(ctx context.Context, args []string) int {
	fs := flag.NewFlagSet("apply", flag.ContinueOnError)
	fs.SetOutput(l.errw)
	file := fs.String("f", "", "manifest file, - for stdin")
	ns := fs.String("n", "", "namespace for objects that name none")
	pos, err := parse(fs, args)
	if err != nil {
		return 2
	}
	if *file == "" || len(pos) != 0 {
		fmt.Fprintln(l.errw, "loopctl: usage: apply -f FILE|-")
		return 2
	}
	objs, err := l.readManifests(*file)
	if err != nil {
		l.fail("%v", err)
		return 1
	}
	for _, o := range objs {
		res, err := place(o, *ns)
		if err != nil {
			l.fail("%s/%s: %v", strings.ToLower(o.Kind), o.Metadata.Name, err)
			continue
		}
		what, err := l.applyOne(ctx, res, o)
		if err != nil {
			l.fail("%s: %v", ref(res, o), err)
			continue
		}
		fmt.Fprintf(l.out, "%s %s\n", ref(res, o), what)
	}
	return 0
}

// applyOne creates the object, or brings the stored one to the manifest's
// spec, labels, annotations and data; status, uid and owners stay as the
// cluster has them. A concurrent writer (409) means: read again, retry.
func (l *cli) applyOne(ctx context.Context, res api.Resource, want *api.Object) (string, error) {
	for attempt := 0; ; attempt++ {
		cur, err := l.c.Get(ctx, res, want.Metadata.Namespace, want.Metadata.Name)
		if client.Code(err) == 404 {
			_, err = l.c.Create(ctx, res, want.Metadata.Namespace, want)
			if client.Code(err) == 409 && attempt < 5 {
				continue // created meanwhile: update it instead
			}
			return "created", err
		}
		if err != nil {
			return "", err
		}
		if same(cur, want) {
			return "unchanged", nil
		}
		next := *cur
		next.Spec = want.Spec
		next.Data = want.Data
		next.Metadata.Labels = want.Metadata.Labels
		next.Metadata.Annotations = want.Metadata.Annotations
		_, err = l.c.Update(ctx, res, &next)
		if client.Code(err) == 409 && attempt < 5 {
			continue
		}
		return "configured", err
	}
}

func same(cur, want *api.Object) bool {
	return sameJSON(cur.Spec, want.Spec) &&
		reflect.DeepEqual(nonNil(cur.Data), nonNil(want.Data)) &&
		reflect.DeepEqual(nonNil(cur.Metadata.Labels), nonNil(want.Metadata.Labels)) &&
		reflect.DeepEqual(nonNil(cur.Metadata.Annotations), nonNil(want.Metadata.Annotations))
}

func nonNil(m map[string]string) map[string]string {
	if m == nil {
		return map[string]string{}
	}
	return m
}

func sameJSON(a, b json.RawMessage) bool {
	var x, y any
	if len(a) > 0 && json.Unmarshal(a, &x) != nil {
		return false
	}
	if len(b) > 0 && json.Unmarshal(b, &y) != nil {
		return false
	}
	return reflect.DeepEqual(x, y)
}

func (l *cli) get(ctx context.Context, args []string) int {
	fs := flag.NewFlagSet("get", flag.ContinueOnError)
	fs.SetOutput(l.errw)
	ns := fs.String("n", "", "namespace (default: default)")
	all := fs.Bool("A", false, "every namespace")
	output := fs.String("o", "", "json for whole objects; default a table")
	reveal := fs.Bool("reveal", false, "show secret values in -o json")
	pos, err := parse(fs, args)
	if err != nil {
		return 2
	}
	if len(pos) < 1 || len(pos) > 2 || (*output != "" && *output != "json") || (*all && *ns != "") {
		fmt.Fprintln(l.errw, "loopctl: usage: get RESOURCE [NAME] [-n NS | -A] [-o json] [--reveal]")
		return 2
	}
	res, err := lookup(pos[0])
	if err != nil {
		l.fail("%v", err)
		return 2
	}
	namespace := ""
	if res.Namespaced && !*all {
		namespace = *ns
		if namespace == "" {
			namespace = "default"
		}
	}
	var objs []*api.Object
	if len(pos) == 2 {
		o, err := l.c.Get(ctx, res, namespace, pos[1])
		if err != nil {
			l.fail("%s/%s: %v", strings.ToLower(res.Kind), pos[1], err)
			return 1
		}
		objs = []*api.Object{o}
	} else {
		list, err := l.c.List(ctx, res, namespace)
		if err != nil {
			l.fail("%s: %v", res.Plural, err)
			return 1
		}
		objs = list.Items
		sort.Slice(objs, func(i, j int) bool {
			a, b := objs[i].Metadata, objs[j].Metadata
			return a.Namespace < b.Namespace || a.Namespace == b.Namespace && a.Name < b.Name
		})
	}
	if *output == "json" {
		for _, o := range objs {
			if !*reveal {
				redact(o)
			}
		}
		var v any = objs
		if len(pos) == 2 {
			v = objs[0]
		} else {
			v = map[string]any{"items": objs}
		}
		b, _ := json.MarshalIndent(v, "", "  ")
		fmt.Fprintf(l.out, "%s\n", b)
		return 0
	}
	if len(objs) == 0 {
		fmt.Fprintf(l.errw, "no %s\n", res.Plural)
		return 0
	}
	table(l.out, res, objs, res.Namespaced && *all)
	return 0
}

// redact keeps a secret's keys and sizes, not its values.
func redact(o *api.Object) {
	for k, v := range o.Data {
		o.Data[k] = fmt.Sprintf("(%d bytes; --reveal to show)", len(v))
	}
}

func table(w io.Writer, res api.Resource, objs []*api.Object, withNS bool) {
	tw := tabwriter.NewWriter(w, 0, 4, 3, ' ', 0)
	var head []string
	if withNS {
		head = append(head, "NAMESPACE")
	}
	head = append(head, "NAME")
	head = append(head, columns(res, nil)...)
	head = append(head, "AGE")
	fmt.Fprintln(tw, strings.Join(head, "\t"))
	for _, o := range objs {
		var row []string
		if withNS {
			row = append(row, o.Metadata.Namespace)
		}
		row = append(row, o.Metadata.Name)
		row = append(row, columns(res, o)...)
		row = append(row, age(o.Metadata.CreationTimestamp))
		fmt.Fprintln(tw, strings.Join(row, "\t"))
	}
	tw.Flush()
}

// columns gives a kind's headings (o == nil) or one row of them.
func columns(res api.Resource, o *api.Object) []string {
	dash := func(s string) string {
		if s == "" {
			return "-"
		}
		return s
	}
	switch res.Kind {
	case "Pod":
		if o == nil {
			return []string{"NODE", "PHASE", "READY", "RESTARTS", "IP"}
		}
		spec, _ := api.Decode[api.PodSpec](o.Spec)
		st, _ := api.Decode[api.PodStatus](o.Status)
		phase := st.Phase
		if st.Reason != "" {
			phase += "/" + st.Reason
		}
		return []string{dash(spec.NodeName), dash(phase), fmt.Sprint(st.Ready), fmt.Sprint(st.RestartCount), dash(st.PodIP)}
	case "Node":
		if o == nil {
			return []string{"READY", "ADDRESS"}
		}
		st, _ := api.Decode[api.NodeStatus](o.Status)
		return []string{fmt.Sprint(st.Ready), dash(st.Address)}
	case "ReplicaSet", "StatefulSet":
		if o == nil {
			return []string{"READY"}
		}
		var spec struct {
			Replicas int `json:"replicas"`
		}
		var st struct {
			ReadyReplicas int `json:"readyReplicas"`
		}
		json.Unmarshal(o.Spec, &spec)
		json.Unmarshal(o.Status, &st)
		return []string{fmt.Sprintf("%d/%d", st.ReadyReplicas, spec.Replicas)}
	case "Job":
		if o == nil {
			return []string{"STATUS", "ACTIVE", "SUCCEEDED", "FAILED"}
		}
		st, _ := api.Decode[api.JobStatus](o.Status)
		return []string{dash(st.Condition), fmt.Sprint(st.Active), fmt.Sprint(st.Succeeded), fmt.Sprint(st.Failed)}
	case "Service":
		if o == nil {
			return []string{"PORT", "SELECTOR"}
		}
		spec, _ := api.Decode[api.ServiceSpec](o.Spec)
		var sel []string
		for k, v := range spec.Selector {
			sel = append(sel, k+"="+v)
		}
		sort.Strings(sel)
		return []string{fmt.Sprintf("%d->%d", spec.Port, spec.Target()), strings.Join(sel, ",")}
	case "Endpoints":
		if o == nil {
			return []string{"ENDPOINTS"}
		}
		spec, _ := api.Decode[api.EndpointsSpec](o.Spec)
		var eps []string
		for _, a := range spec.Addresses {
			eps = append(eps, fmt.Sprintf("%s:%d", a.IP, a.Port))
		}
		return []string{dash(strings.Join(eps, ","))}
	case "Secret":
		if o == nil {
			return []string{"KEYS"}
		}
		return []string{fmt.Sprint(len(o.Data))}
	}
	return nil
}

func age(ts string) string {
	t, err := time.Parse(time.RFC3339, ts)
	if err != nil {
		return "-"
	}
	d := time.Since(t).Round(time.Second)
	switch {
	case d < 2*time.Minute:
		return fmt.Sprintf("%ds", int(d.Seconds()))
	case d < 2*time.Hour:
		return fmt.Sprintf("%dm", int(d.Minutes()))
	case d < 48*time.Hour:
		return fmt.Sprintf("%dh", int(d.Hours()))
	}
	return fmt.Sprintf("%dd", int(d.Hours()/24))
}

func (l *cli) delete(ctx context.Context, args []string) int {
	fs := flag.NewFlagSet("delete", flag.ContinueOnError)
	fs.SetOutput(l.errw)
	file := fs.String("f", "", "delete the objects of a manifest")
	ns := fs.String("n", "", "namespace (default: default)")
	pos, err := parse(fs, args)
	if err != nil {
		return 2
	}
	type target struct {
		res api.Resource
		o   *api.Object
	}
	var targets []target
	switch {
	case *file != "" && len(pos) == 0:
		objs, err := l.readManifests(*file)
		if err != nil {
			l.fail("%v", err)
			return 1
		}
		for _, o := range objs {
			res, err := place(o, *ns)
			if err != nil {
				l.fail("%s/%s: %v", strings.ToLower(o.Kind), o.Metadata.Name, err)
				continue
			}
			targets = append(targets, target{res, o})
		}
	case *file == "" && len(pos) == 2:
		res, err := lookup(pos[0])
		if err != nil {
			l.fail("%v", err)
			return 2
		}
		o := &api.Object{Kind: res.Kind, Metadata: api.Meta{Name: pos[1]}}
		if res.Namespaced {
			o.Metadata.Namespace = *ns
			if o.Metadata.Namespace == "" {
				o.Metadata.Namespace = "default"
			}
		}
		targets = append(targets, target{res, o})
	default:
		fmt.Fprintln(l.errw, "loopctl: usage: delete RESOURCE NAME [-n NS] | delete -f FILE|-")
		return 2
	}
	for _, t := range targets {
		if err := l.c.Delete(ctx, t.res, t.o.Metadata.Namespace, t.o.Metadata.Name, ""); err != nil {
			l.fail("%s: %v", ref(t.res, t.o), err)
			continue
		}
		fmt.Fprintf(l.out, "%s deleted\n", ref(t.res, t.o))
	}
	return 0
}
