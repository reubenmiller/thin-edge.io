#!/bin/sh
# Records the modules which are installed, along with the content of their file
case "$1" in
    list) ;;
    update-list) exit 1 ;;
    install) cat "$4" >>/tmp/installed ;;
esac
