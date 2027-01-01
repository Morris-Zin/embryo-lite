# How much can this server take?

`run.sh` measures it on the server itself while the shops are closed. It makes a database system, a server, a web server and an account of its own, fills them with three years of made-up sales, measures for about 20 minutes and takes everything away. The shops' program and database keep running and are only counted, before and after. Needs 15 GB of free disk.

    sudo bash deploy/limits/run.sh look      # only reads
    sudo bash deploy/limits/run.sh start     # in the background, from 20:00 to 00:30 in Yangon
    sudo bash deploy/limits/run.sh report
    sudo bash deploy/limits/run.sh stop      # ends it early and takes everything away

It ends by itself when the shops' server stops answering, when less than 5 GB of disk are left, and at 01:30, before the nightly backup. The tester runs on the same processors, so the real limit is a little higher. The way through the internet is not measured.

`load-src` is made from [the older tester](../rehearsal/storm) and adds encryption, mixtures of work, cards, photos, orders and expenses.
