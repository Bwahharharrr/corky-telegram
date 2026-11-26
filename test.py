#!/usr/bin/env python3
import argparse
import json
import os
from pathlib import Path
import sys

if __name__ == "__main__" and sys.prefix == sys.base_prefix:
    # Direct invocation uses the project's dependencies when its venv exists.
    project_python = Path(__file__).resolve().parent / ".venv" / "bin" / "python"
    if project_python.is_file():
        os.execv(project_python, [str(project_python), *sys.argv])

import zmq


def send_message(destination="telegram", chat_id=None, subscriber_list=None, text="Test message", 
                 status="ok", action="send_message", endpoint="tcp://127.0.0.1:6565", debug=False,
                 image_path=None):
    """
    Send a message to the Telegram bot via ZMQ
    
    Args:
        destination: The destination identifier
        chat_id: Optional chat ID to send message to a specific chat
        subscriber_list: Optional subscriber list name to send message to all subscribers in the list
        text: The message text to send
        status: Status field for the message
        action: Action to perform
        endpoint: ZMQ endpoint to connect to
        debug: Enable extra debugging information
        image_path: Optional path to an image file to send with the message
    """
    # Create the data payload
    data = {"text": text}
    if chat_id is not None:
        data["chat_id"] = chat_id
    if subscriber_list is not None:
        data["subscriber_list"] = subscriber_list
    if image_path is not None:
        data["image_path"] = image_path
    
    frames = [destination.encode(), json.dumps([status, action, data], default=str).encode()]
    if debug:
        print(f"Sending frames: {frames!r}")

    with zmq.Context() as context, context.socket(zmq.DEALER) as socket:
        socket.setsockopt(zmq.IDENTITY, b"test-client")
        socket.setsockopt(zmq.IMMEDIATE, 1)
        socket.setsockopt(zmq.SNDTIMEO, 3000)
        socket.setsockopt(zmq.LINGER, 1000)
        socket.connect(endpoint)
        try:
            socket.send_multipart(frames)
        except zmq.Again:
            raise SystemExit(f"Timed out sending to the ZMQ broker at {endpoint}") from None
    print(f"Submitted message for {destination} to the ZMQ broker")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description='Send a message to Telegram bot via ZMQ')
    parser.add_argument('--destination', type=str, default='telegram',
                       help='Destination identifier')
    parser.add_argument('--chat-id', type=int, help='Chat ID to send message to')
    parser.add_argument('--list', type=str, help='Subscriber list name to send message to')
    parser.add_argument('--text', type=str, default='Test message from Python ZMQ client', 
                       help='Message text to send')
    parser.add_argument('--status', type=str, default='ok',
                       help='Status field for the message')
    parser.add_argument('--action', type=str, default='send_message',
                       help='Action to perform')
    parser.add_argument('--endpoint', type=str, default='tcp://127.0.0.1:6565',
                       help='ZMQ endpoint to connect to')
    parser.add_argument('--debug', action='store_true',
                       help='Enable extra debugging information')
    parser.add_argument('--image', type=str, help='Path to an image file to send with the message')
    
    args = parser.parse_args()
    
    # Ensure at least one destination is specified
    if args.chat_id is None and args.list is None:
        print("No destination specified. Message will be sent to the owner's chat ID.")
    
    send_message(
        destination=args.destination,
        chat_id=args.chat_id,
        subscriber_list=args.list,
        text=args.text,
        status=args.status,
        action=args.action,
        endpoint=args.endpoint,
        debug=args.debug,
        image_path=args.image
    )
