# QiTech-Lib
Contains basic building blocks for creating machines with EtherCAT, Serial etc.
The API for controlling certain hardware is not yet considered stable and may change drastically. 
If you want to avoid refactoring make sure to wait for the first "stable" release.

## Trying it without hardware
[`examples/mock_minimal.rs`](examples/mock_minimal.rs) runs an EL1002 on a mock EtherCAT master,
so it needs no bus or network interface:

```bash
cargo run --example mock_minimal
```

[`examples/mock_state_machine.rs`](examples/mock_state_machine.rs) runs the full EtherCAT state
machine on the mock. On Linux it listens on a unix socket (default `/tmp/qitech_mock.sock`, or
the first argument) where you can read and write the process data while it runs:

```bash
cargo run --example mock_state_machine -- /tmp/qitech_mock.sock

# in a second terminal
echo "list" | socat - UNIX-CONNECT:/tmp/qitech_mock.sock                 # subdevices and their process data
echo "set in 0x1000 0 0x03" | socat - UNIX-CONNECT:/tmp/qitech_mock.sock # turn both EL1002 inputs on
echo "get out 0x1001" | socat - UNIX-CONNECT:/tmp/qitech_mock.sock       # read what the output terminal received
```

`set <in|out> <address> <byte offset> <bytes...>` writes bytes into a subdevice's inputs or
outputs, and `get <in|out> <address>` prints them as hex. Each command is answered with one
line.
