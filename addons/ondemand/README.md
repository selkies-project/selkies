# Selkies for Open OnDemand

A [batch connect](https://osc.github.io/ood-documentation/latest/how-tos/app-development/interactive.html)
app on the basic template: the job runs `selkies session` on the port the
portal picks, and the portal's reverse proxy (`/rnode/<host>/<port>/`) carries
the page and its WebSocket to the browser, behind the portal's own login.
Selkies runs in secure mode: the job provisions one session token, which the
view's link carries in its fragment, so nobody else on the cluster network
reaches the port and no access log records the token.

```bash
sudo cp -r addons/ondemand /var/www/ood/apps/sys/selkies
```

Adapt `form.yml` to the site: the cluster, and in `selkies_command` how the node
finds Selkies (`selkies session`, from Selkies 2.1.0, out of a native package or
a module, `<AppImage> session`, or `apptainer exec --nv <image> selkies
session`); `submit.yml.erb` takes what the scheduler needs beyond the hours and
the queue. The node needs a desktop and `curl`; the native package and the AppImage bring
their own Xvfb for the X11 backend. The portal's `host_regex` has to admit it, as for every interactive app.
